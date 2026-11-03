// @formal surface requirement=resource.skills.version_pinning
// @formal reason: Explicit saved-version handoff edits an ordinary Agent draft; publication and execution remain separate commands.
import { useEffect, useRef } from "react";
import type { AgentConfig } from "../../lib/api/types";
import { skillReferenceId, type updateSkillReference } from "../../lib/agent-skill-reference";

/** A saved Skill's explicit test action attaches its immutable selector to the
 * ordinary new-Agent draft. It never saves, publishes or starts that Agent. */
export function useSkillTestHandoff(scope: string, binding: ReturnType<typeof updateSkillReference> | undefined, config: AgentConfig, patch: (value: Partial<AgentConfig>) => void) {
  const applied = useRef("");
  const identity = JSON.stringify([scope, binding]);
  useEffect(() => {
    if (!binding || applied.current === identity) return;
    patch({ skills: [...config.skills.filter(skill => skillReferenceId(skill) !== binding.skill_id), binding] });
    applied.current = identity;
  }, [binding, config.skills, identity, patch]);
}
