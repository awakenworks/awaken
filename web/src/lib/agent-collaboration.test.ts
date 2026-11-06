import { describe, expect, it } from "vitest";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import PublicationSnapshotSummary from "../components/agent/PublicationSnapshotSummary";
import type { AgentConfigItem } from "./api/types";
import {
  agentTarget,
  collaborationIssues,
  isAdvisorTarget,
  delegateTargetView,
  projectCollaborations,
  rosterOf,
  withRoster,
} from "./agent-collaboration";

const agent = (id: string, multiagent?: AgentConfigItem["multiagent"], metadata: Record<string, string> = {}): AgentConfigItem => ({
  id,
  model: { mode: "auto" },
  tools: [],
  mcp_servers: [],
  skills: [],
  max_steps: 8,
  plugins: [],
  plugin_config: {},
  context_policy: { kind: "keep_all" },
  multiagent,
  metadata,
});

describe("Agent collaboration projection", () => {
  it.each([
    { roster: [{ type: "self" }], error: undefined },
    { roster: ["reviewer", { type: "agent", id: "coder", version: 2 }], error: undefined },
    { roster: Array.from({ length: 21 }, () => ({ type: "self" })), error: "at most 20" },
    { roster: [{ type: "advisor", model: "one" }, { type: "advisor", model: "two" }], error: "Only one Advisor" },
    { roster: [{ type: "advisor", model: " " }], error: "Choose an Advisor model" },
    { roster: [" "], error: "needs an id" },
    { roster: ["lead"], error: "recursive switch" },
    { roster: [{ type: "agent", id: "reviewer", version: 0 }], error: "at least 1" },
    { roster: ["reviewer", { type: "agent", id: "reviewer", version: 2 }], error: "duplicated" },
  ] as Array<{ roster: NonNullable<AgentConfigItem["multiagent"]>["agents"]; error?: string }>)("projects existing collaboration feedback for $error", ({ roster, error }) => {
    // Cause/effect table: R1 self/valid distinct routes -> no blocker; R2 >20;
    // R3 multiple Advisors; R4 missing Advisor model; R5 empty external id;
    // R6 external self; R7 invalid pinned version; R8 duplicate external id ->
    // existing localized feedback + exact owner path. None depends on mounted
    // editor state, publication catalog availability or a server mutation.
    const config = agent("lead", { type: "coordinator", agents: roster });
    const before = JSON.stringify(config);
    const issues = collaborationIssues(config);
    if (error) expect(issues.some((issue) => issue.message.includes(error) && issue.path.startsWith("multiagent"))).toBe(true);
    else expect(issues).toEqual([]);
    expect(JSON.stringify(config)).toBe(before);
  });
  const rosterCases: Array<[string, AgentConfigItem["multiagent"], boolean]> = [
    ["explicit opt-out", null, false],
    ["absent roster", undefined, false],
    ["explicit self target", { type: "coordinator", agents: [{ type: "self" }] }, true],
  ];
  it.each(rosterCases)("projects %s without a second default", (_, roster, recursive) => {
    // DT-R: R1 null and R2 absent -> no targets, no recursive relationship,
    // summary says no auxiliary; R3 explicit self -> one inherited child.
    // The compiler owns target admission; this is a read-only projection of the
    // same authored declaration, never a second runtime or creation default.
    const config = agent("lead", roster);
    const before = JSON.stringify(config);
    expect(rosterOf(config)).toEqual(recursive ? [{ id: "lead", recursiveSelf: true }] : []);
    expect(projectCollaborations([config]).recursiveCoordinatorIds.has("lead")).toBe(recursive);
    const summary = renderToStaticMarkup(createElement(PublicationSnapshotSummary, { config, resources: [], resourceRevision: 0 }));
    if (recursive) expect(summary).toContain("built-in auxiliary · inherited");
    else {
      expect(summary).toContain("No auxiliary Agents are included.");
      expect(summary).not.toContain("built-in auxiliary · inherited");
    }
    expect(JSON.stringify(config)).toBe(before);
  });
  it("normalizes dynamic, pinned and self roster entries", () => {
    expect(delegateTargetView("researcher", "lead")).toEqual({ id: "researcher", recursiveSelf: false });
    expect(delegateTargetView({ type: "agent", id: "coder", version: 4 }, "lead"))
      .toEqual({ id: "coder", version: 4, recursiveSelf: false });
    expect(delegateTargetView({ type: "self" }, "lead"))
      .toEqual({ id: "lead", recursiveSelf: true });
    expect(withRoster([agentTarget("coder", 4)])).toEqual({
      type: "coordinator",
      agents: [{ type: "agent", id: "coder", version: 4 }],
    });
  });

  it("derives relationships only from native rosters, independent of legacy metadata", () => {
    // DT-ROSTER: actual roster -> coordinator/edge; legacy ownership metadata
    // alone -> no edge or hidden Agent. Referenced leaf and standalone leaf
    // remain distinct; self and missing targets keep their original meanings.
    const projected = projectCollaborations([
      agent("lead", { type: "coordinator", agents: ["researcher", "missing", { type: "self" }] }),
      agent("researcher", undefined, { "awaken.parent_agent_id": "lead", "awaken.agent_role": "auxiliary" }),
      agent("unused", undefined, { "awaken.parent_agent_id": "lead", "awaken.agent_role": "auxiliary" }),
    ]);
    expect(projected.coordinators.map((item) => item.id)).toEqual(["lead"]);
    expect([...projected.referencedAgentIds]).toEqual(["researcher", "missing"]);
    expect(projected.brokenReferences).toEqual([{ coordinatorId: "lead", targetId: "missing" }]);
    expect([...projected.recursiveCoordinatorIds]).toEqual(["lead"]);
    expect(projected.standaloneAgents.map((item) => item.id)).toEqual(["unused"]);
  });

  it("keeps the existing Advisor contract separate from delegate identities", () => {
    // DT-ADVISOR: advisor-only roster is configured collaboration, but creates
    // no Agent dependency, missing reference or self copy. A mixed roster keeps
    // only its actual Agent targets in the delegation projection; the reviewed
    // publication still displays the advisor model separately.
    const advisor = { type: "advisor" as const, model: "review-model" };
    const config = agent("lead", { type: "coordinator", agents: [advisor] });
    const projection = projectCollaborations([config]);
    expect(isAdvisorTarget(advisor)).toBe(true);
    expect(rosterOf(config)).toEqual([]);
    expect(projection.coordinators.map((item) => item.id)).toEqual(["lead"]);
    expect([...projection.referencedAgentIds]).toEqual([]);
    expect(projection.brokenReferences).toEqual([]);
    expect(projection.standaloneAgents).toEqual([]);
    expect(rosterOf({ ...config, multiagent: { type: "coordinator", agents: [advisor, "reviewer"] } })).toEqual([{ id: "reviewer", recursiveSelf: false }]);
    const html = renderToStaticMarkup(createElement(PublicationSnapshotSummary, { config, resources: [], resourceRevision: 0 }));
    expect(html).toContain("review-model");
    expect(html).not.toContain("anthropic.advisor");
  });
});
