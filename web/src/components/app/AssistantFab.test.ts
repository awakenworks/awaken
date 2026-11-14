import { expect, it } from "vitest";
import { routeContext } from "./AssistantFab";

it("emits the same decoded scope identity as the editor router", () => {
  // DT-EVENT-IDENTITY: R1 ordinary ids -> unchanged; R2 encoded Workspace and
  // Agent segments -> the same decoded useParams identity; R3 reserved new id
  // (including encoded spelling) -> no saved Agent target; R4 malformed escape
  // -> no shell crash or invented replacement scope.
  expect(routeContext("/w/default/agents/reviewer")).toEqual({ wsId: "default", targetAgentId: "reviewer" });
  expect(routeContext("/w/team%20space/agents/agent%2Fchild")).toEqual({ wsId: "team space", targetAgentId: "agent/child" });
  expect(routeContext("/w/team/agents/%6Eew")).toEqual({ wsId: "team", targetAgentId: undefined });
  expect(routeContext("/w/bad%escape/agents/reviewer")).toEqual({ wsId: "bad%escape", targetAgentId: "reviewer" });
});
