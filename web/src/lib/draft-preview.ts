// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Draft preview registration keys one operation per changed Draft intent.
import { api, ws } from "./api/client";
import type { AgentConfig, InputBinding } from "./api/types";

export function draftPreviewSignature(draft: AgentConfig, resources: InputBinding[], environmentId?: string): string {
  return JSON.stringify([draft, resources, ...(environmentId ? [environmentId] : [])]);
}

export function draftPreviewRequest(previewId: string, draft: AgentConfig, resources: InputBinding[]) {
  return {
    config: draft,
    resources: { agent_id: previewId, inputs: resources, revision: 1 },
  };
}

export interface DraftPreviewAttempt {
  signature: string;
  externalThreadId: string;
  nextPreviewId: string;
}

/** Preserve unknown operation coordinates. Changed intent is a new operation,
 * never a retry of the old Session. Both interactive and paired tests use it. */
export function selectDraftPreviewAttempt(current: DraftPreviewAttempt | undefined, signature: string, randomId: () => string = () => crypto.randomUUID()): DraftPreviewAttempt {
  return current?.signature === signature ? current : {
    signature, externalThreadId: randomId(), nextPreviewId: `preview-${randomId()}`,
  };
}

export async function registerDraftPreview(previewId: string, draft: AgentConfig, resources: InputBinding[]) {
  await api.post(ws(`/v1/config/agent-previews/${previewId}`), draftPreviewRequest(previewId, draft, resources));
}

export function releaseDraftPreview(previewId: string): Promise<unknown> {
  return api.del(ws(`/v1/config/agent-previews/${previewId}`));
}
