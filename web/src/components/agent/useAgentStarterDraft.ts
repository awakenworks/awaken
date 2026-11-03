// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Template selection changes the existing Agent draft; local run inputs grant no effects.
import { useEffect, useRef, useState } from "react";
import type { AgentConfig, AgentToolsetCap } from "../../lib/api/types";
import { pluginEnablementPatch } from "../../lib/agent-plugin-config";
import { selectedAgentToolIds, withSelectedAgentTools } from "../../lib/agent-toolsets";
import { starterAgentId, starterById, starterOutcomeDraft, type StarterTemplate } from "../../lib/agent-starters";
import { emptyOutcomeDraft, type OutcomeDraft } from "../../lib/session-outcome";

export function useAgentStarterDraft({ config, toolset, availableTools, availablePlugins, initialTemplateId, ready, onPatch, resetKey }: {
  config: AgentConfig; toolset?: AgentToolsetCap; availableTools: string[]; availablePlugins: string[];
  initialTemplateId?: string; ready: boolean; onPatch: (patch: Partial<AgentConfig>) => void;
  /** A new authoring target (another Agent or Workspace) starts a fresh run draft. */
  resetKey?: string;
}) {
  const [selectedTemplate, setSelectedTemplate] = useState("");
  const [task, setTask] = useState("");
  const [outcomeEnabled, setOutcomeEnabled] = useState(false);
  const [outcomeProposed, setOutcomeProposed] = useState(false);
  const [outcomeDraft, setOutcomeDraft] = useState<OutcomeDraft>(emptyOutcomeDraft);
  const seededTemplate = useRef<string | undefined>(undefined);
  const lastResetKey = useRef(resetKey);
  useEffect(() => {
    if (lastResetKey.current === resetKey) return;
    lastResetKey.current = resetKey;
    setSelectedTemplate(""); setTask(""); setOutcomeEnabled(false); setOutcomeProposed(false); setOutcomeDraft(emptyOutcomeDraft());
    seededTemplate.current = undefined;
  }, [resetKey]);
  const applyTemplate = (template: StarterTemplate) => {
    setSelectedTemplate(template.id);
    const tools = template.suggestedTools.filter((id) => availableTools.includes(id));
    const selectedTools = selectedAgentToolIds(config.tools, toolset?.members ?? []);
    const plugins = (template.suggestedPlugins ?? []).filter((id) => availablePlugins.includes(id));
    onPatch({ id: starterAgentId(config.id, template.id), name: template.name, description: template.description,
      system: template.system,
      tools: toolset ? withSelectedAgentTools(config.tools, Array.from(new Set([...selectedTools, ...tools])), toolset.members, toolset.default_config.permission_policy) : config.tools,
      ...pluginEnablementPatch(config, plugins, true),
    });
    setTask(template.firstTask);
    const proposal = starterOutcomeDraft(template);
    setOutcomeProposed(proposal != null);
    setOutcomeDraft(proposal ?? emptyOutcomeDraft());
    if (!proposal) setOutcomeEnabled(false);
  };
  useEffect(() => {
    if (!ready) return;
    const starter = starterById(initialTemplateId);
    if (!starter || seededTemplate.current === starter.id) return;
    seededTemplate.current = starter.id;
    applyTemplate(starter);
  }, [initialTemplateId, ready]);
  return { selectedTemplate, applyTemplate, task, setTask, outcomeEnabled, setOutcomeEnabled,
    outcomeProposed, outcomeDraft, setOutcomeDraft };
}

export type AgentStarterDraft = ReturnType<typeof useAgentStarterDraft>;
