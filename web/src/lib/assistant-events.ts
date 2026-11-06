// @formal surface requirement=product.admin_tools.private_registry
// @formal reason: Successful authoring result projection is a browser presentation boundary.
// Small browser event seam between the editor and the global Console Assistant panel.
// The config plane remains the source of truth; events only coordinate UI refresh and
// automated repair without coupling either surface to the other's React tree.
import type { SessionEvent } from "./api/types";

export const ASSISTANT_REQUEST_EVENT = "awaken:assistant-request";
export const AGENT_DRAFT_CHANGED_EVENT = "awaken:agent-draft-changed";
export const ASSISTANT_SETTLED_EVENT = "awaken:assistant-settled";
export interface AgentDraftChangedDetail { workspaceId: string; id: string; paths: string[] }
export interface AssistantSettledDetail { workspaceId: string; id?: string }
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
export function assistantDraftChange(tool: SessionEvent, result?: SessionEvent): { id: string; paths: string[] } | undefined {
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
  return { id: tool.input.id, paths };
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
