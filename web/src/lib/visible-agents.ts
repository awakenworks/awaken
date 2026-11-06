import type { AgentConfigItem } from "./api/types";

/** Every person-authored Agent, including Agents referenced by other rosters. */
export function authoredAgents(agents: AgentConfigItem[] | undefined): AgentConfigItem[] {
  return (agents ?? []).filter((agent) => agent.metadata?.["awaken.internal"] !== "model-test");
}
