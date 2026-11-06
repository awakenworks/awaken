import type {
  AgentConfigItem,
  DelegationLimits,
  MultiagentConfig,
  MultiagentTarget,
} from "./api/types";

export const DEFAULT_DELEGATION_LIMITS: DelegationLimits = {
  max_depth: 8,
  max_parallel: 8,
  max_total: 64,
};
export const CONSERVATIVE_DELEGATION_LIMITS: DelegationLimits = {
  max_depth: 2,
  max_parallel: 2,
  max_total: 8,
};
export interface DelegateTargetView {
  id: string;
  version?: number;
  recursiveSelf: boolean;
}

export function isAdvisorTarget(target: MultiagentTarget): target is Extract<MultiagentTarget, { type: "advisor" }> {
  return typeof target !== "string" && target.type === "advisor";
}

export function delegateTargetView(target: MultiagentTarget, ownerId: string): DelegateTargetView {
  if (typeof target === "string") return { id: target, recursiveSelf: false };
  if (target.type === "self") return { id: ownerId, recursiveSelf: true };
  if (isAdvisorTarget(target)) return { id: "anthropic.advisor", recursiveSelf: false };
  return { id: target.id, version: target.version, recursiveSelf: false };
}

export function agentTarget(id: string, version?: number): MultiagentTarget {
  return version === undefined ? id : { type: "agent", id, version };
}

export function rosterOf(
  config: Pick<AgentConfigItem, "id" | "multiagent"> & Partial<Pick<AgentConfigItem, "metadata">>,
): DelegateTargetView[] {
  // Missing/null is an empty authored roster, never a request to synthesize a
  // recursive child. New-Draft defaults belong only to BLANK_AGENT_CONFIG.
  return (config.multiagent?.agents ?? []).filter((target) => !isAdvisorTarget(target))
    .map((target) => delegateTargetView(target, config.id));
}

export function withRoster(targets: MultiagentTarget[]): MultiagentConfig | null {
  return targets.length > 0 ? { type: "coordinator", agents: targets } : null;
}

/** Existing editor feedback shared with task admission: hidden panes cannot
 * defer it. Backend publication remains the semantic authority. */
export function collaborationIssues(config: Pick<AgentConfigItem, "id" | "multiagent">): Array<{
  path: string; message: string; values?: Record<string, string>;
}> {
  const roster = config.multiagent?.agents ?? [];
  if (roster.length > 20) return [{ path: "multiagent", message: "A coordinator can contain at most 20 entries." }];
  const issues: ReturnType<typeof collaborationIssues> = [];
  const seen = new Set<string>();
  if (roster.filter(isAdvisorTarget).length > 1) issues.push({ path: "multiagent", message: "Only one Advisor may be configured." });
  roster.forEach((target, index) => {
    const path = `multiagent.agents.${index}`;
    if (isAdvisorTarget(target)) {
      if (!target.model.trim()) issues.push({ path: `${path}.model`, message: "Choose an Advisor model." });
      return;
    }
    const view = delegateTargetView(target, config.id);
    if (!view.recursiveSelf && !view.id.trim()) issues.push({ path, message: "Every auxiliary Agent needs an id." });
    if (!view.recursiveSelf && view.id === config.id) issues.push({ path, message: "Use the recursive switch instead of selecting this Agent directly." });
    if (view.version !== undefined && view.version < 1) issues.push({ path: `${path}.version`, message: "Pinned versions must be at least 1." });
    if (!view.recursiveSelf) {
      if (seen.has(view.id)) issues.push({ path, message: "Agent {value0} is duplicated.", values: { value0: view.id } });
      seen.add(view.id);
    }
  });
  return issues;
}

export interface CollaborationProjection {
  coordinators: AgentConfigItem[];
  referencedAgentIds: Set<string>;
  brokenReferences: Array<{ coordinatorId: string; targetId: string }>;
  recursiveCoordinatorIds: Set<string>;
  standaloneAgents: AgentConfigItem[];
}

export function projectCollaborations(agents: AgentConfigItem[]): CollaborationProjection {
  const known = new Set(agents.map((agent) => agent.id));
  const referencedAgentIds = new Set<string>();
  const brokenReferences: Array<{ coordinatorId: string; targetId: string }> = [];
  const recursiveCoordinatorIds = new Set<string>();
  const coordinators = agents.filter((agent) => (agent.multiagent?.agents.length ?? 0) > 0);

  for (const coordinator of coordinators) {
    for (const target of rosterOf(coordinator)) {
      if (target.recursiveSelf) {
        recursiveCoordinatorIds.add(coordinator.id);
        continue;
      }
      referencedAgentIds.add(target.id);
      if (!known.has(target.id)) {
        brokenReferences.push({ coordinatorId: coordinator.id, targetId: target.id });
      }
    }
  }

  return {
    coordinators,
    referencedAgentIds,
    brokenReferences,
    recursiveCoordinatorIds,
    standaloneAgents: agents.filter((agent) => !agent.multiagent?.agents.length && !referencedAgentIds.has(agent.id)),
  };
}
