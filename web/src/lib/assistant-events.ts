// @formal surface requirement=product.admin_tools.private_registry
// @formal reason: Successful authoring result projection is a browser presentation boundary.
// Small browser event seam between the editor and the global Console Assistant panel.
// The config plane remains the source of truth; events only coordinate UI refresh and
// automated repair without coupling either surface to the other's React tree.
import type { SessionEvent } from "./api/types";

export const ASSISTANT_REQUEST_EVENT = "awaken:assistant-request";
export const AGENT_DRAFT_CHANGED_EVENT = "awaken:agent-draft-changed";
export const DEPLOYMENT_PROPOSAL_EVENT = "awaken:deployment-proposal";
export const ASSISTANT_SETTLED_EVENT = "awaken:assistant-settled";

export const CONSOLE_CONTEXT_START = "\n\n<console-context>";
export const CONSOLE_CONTEXT_END = "</console-context>";

/** Combine the operator's human-readable request (first) with hidden machine
 * instructions inside `<console-context>...</console-context>`. Ordinary chat
 * bubbles strip the bounded block while Trace retains the full committed text. */
export function wrapConsoleContextMessage(visibleUserText: string, machineContext: string): string {
  const visible = visibleUserText.trim();
  const context = machineContext.trim();
  if (!context) return visible;
  if (!visible) return `<console-context>\n${context}\n${CONSOLE_CONTEXT_END}`;
  return `${visible}${CONSOLE_CONTEXT_START}\n${context}\n${CONSOLE_CONTEXT_END}`;
}
export interface AgentDraftChangedDetail {
  workspaceId: string;
  id: string;
  paths: string[];
  tool?: "admin_draft_agent" | "admin_patch_agent";
  sessionId?: string;
}
export interface AssistantSettledDetail { workspaceId: string; id?: string }
export interface DeploymentProposalDetail {
  workspaceId: string;
  sessionId: string;
  callId: string;
  proposal: AssistantDeploymentProposal;
}
/** The Assistant asks the open Agent editor to show its in-place Models drawer. */
export const MANAGE_MODELS_EVENT = "awaken:manage-models";

export interface AssistantRequestDetail {
  targetAgentId?: string;
  requestId: string;
  message?: string;
}

/** The sole successful committed pair predicate for authoring projections.
 * SessionLog owns pairing; a request, prose answer or unprocessed result never
 * becomes a saved configuration or a reviewable Skill candidate. */
function committedAssistantResult(tool: SessionEvent, result?: SessionEvent): result is Extract<SessionEvent, { type: "agent.tool_result" }> {
  if (tool.type !== "agent.tool_use" || result?.type !== "agent.tool_result"
    || result.tool_use_id !== tool.id || result.is_error === true || !result.processed_at) return false;
  return !/^unknown tool(?:\s|:)/i.test((result.content ?? []).map(block => block.type === "text" ? block.text : "").join("\n").trim());
}

/** Both the result card and editor refresh consume the same successful pair
 * from SessionLog.results. A tool request is not an authored configuration. */
export function assistantDraftChange(tool: SessionEvent, result?: SessionEvent): { id: string; paths: string[]; tool: "admin_draft_agent" | "admin_patch_agent" } | undefined {
  if (tool.type !== "agent.tool_use" || !committedAssistantResult(tool, result)
    || !["admin_draft_agent", "admin_patch_agent"].includes(tool.name)
    || typeof tool.input.id !== "string" || !tool.input.id.trim()) return;
  const authored = tool.input.patch && typeof tool.input.patch === "object" && !Array.isArray(tool.input.patch)
    ? tool.input.patch as Record<string, unknown> : tool.input;
  const aliases: Record<string, string> = { instructions: "system", tool_ids: "tools" };
  const paths = Object.keys(authored).filter((key) => key !== "id").flatMap((key) => {
    if (key === "plugin_config" && authored[key] && typeof authored[key] === "object" && !Array.isArray(authored[key])) {
      return Object.keys(authored[key] as Record<string, unknown>).map((plugin) => `plugin_config.${plugin}`);
    }
    return [aliases[key] ?? key];
  });
  return { id: tool.input.id, paths, tool: tool.name as "admin_draft_agent" | "admin_patch_agent" };
}

export interface AssistantSkillProposal {
  files: { path: string; content: string; executable: boolean }[];
  displayTitle?: string;
  bundleSha256: string;
}

/** A candidate is untrusted editing input. Only the original Skills API can
 * save/publish it; this projection neither validates paths nor grants execution. */
export function assistantSkillProposal(tool: SessionEvent, result?: SessionEvent): AssistantSkillProposal | undefined {
  if (tool.type !== "agent.tool_use" || tool.name !== "admin_draft_skill" || !committedAssistantResult(tool, result)) return;
  try {
    const value = JSON.parse((result.content ?? []).map(block => block.type === "text" ? block.text : "").join("\n"));
    if (value?.kind !== "skill_bundle_proposal" || value.published !== false
      || typeof value.bundle_sha256 !== "string" || !/^sha256:[a-f0-9]{64}$/.test(value.bundle_sha256)
      || !Array.isArray(value.files) || !value.files.length
      || !value.files.every((file: unknown) => file && typeof file === "object"
        && typeof (file as Record<string, unknown>).path === "string"
        && typeof (file as Record<string, unknown>).content === "string"
        && typeof (file as Record<string, unknown>).executable === "boolean")
      || (value.display_title != null && typeof value.display_title !== "string")) return;
    return { files: value.files, displayTitle: value.display_title ?? undefined, bundleSha256: value.bundle_sha256 };
  } catch { return; }
}

export interface AssistantDeploymentRunPreview {
  utcMs: number;
  utc: string;
  local: string;
}

export interface AssistantDeploymentProposal {
  admitted: boolean;
  name: string;
  agent: string;
  environmentId: string;
  expression: string;
  timezone: string;
  message: string;
  nextRuns: AssistantDeploymentRunPreview[];
  warnings: string[];
  availableAgents?: string[];
}

/** Read-only Deployment schedule proposal projection. Only the explicit
 * Deployments API (`POST /v1/deployments`) creates a Deployment. */
export function assistantDeploymentProposal(tool: SessionEvent, result?: SessionEvent): AssistantDeploymentProposal | undefined {
  if (tool.type !== "agent.tool_use" || tool.name !== "admin_preview_deployment" || !committedAssistantResult(tool, result)) return;
  try {
    const value = JSON.parse((result.content ?? []).map(block => block.type === "text" ? block.text : "").join("\n"));
    const schedule = value?.schedule;
    if (value?.kind !== "deployment_proposal" || value.created !== false
      || typeof value.admitted !== "boolean"
      || typeof value.name !== "string" || !value.name.trim()
      || typeof value.agent !== "string" || !value.agent.trim()
      || typeof value.environment_id !== "string" || !value.environment_id.trim()
      || !schedule || typeof schedule !== "object" || Array.isArray(schedule)
      || schedule.type !== "cron"
      || typeof schedule.expression !== "string" || !schedule.expression.trim()
      || typeof schedule.timezone !== "string" || !schedule.timezone.trim()
      || typeof value.message !== "string" || !value.message.trim()
      || !Array.isArray(value.next_runs)
      || !Array.isArray(value.warnings)
      || !value.warnings.every((warning: unknown) => typeof warning === "string")) return;
    const nextRuns: AssistantDeploymentRunPreview[] = [];
    for (const run of value.next_runs) {
      if (!run || typeof run !== "object" || Array.isArray(run)
        || typeof (run as Record<string, unknown>).utc_ms !== "number"
        || typeof (run as Record<string, unknown>).utc !== "string"
        || typeof (run as Record<string, unknown>).local !== "string") return;
      nextRuns.push({
        utcMs: (run as Record<string, unknown>).utc_ms as number,
        utc: (run as Record<string, unknown>).utc as string,
        local: (run as Record<string, unknown>).local as string,
      });
    }
    const availableAgents = Array.isArray(value.available_agents) && value.available_agents.every((id: unknown) => typeof id === "string")
      ? value.available_agents as string[]
      : undefined;
    return {
      admitted: value.admitted,
      name: value.name,
      agent: value.agent,
      environmentId: value.environment_id,
      expression: schedule.expression,
      timezone: schedule.timezone,
      message: value.message,
      nextRuns,
      warnings: value.warnings,
      ...(availableAgents ? { availableAgents } : {}),
    };
  } catch { return; }
}
