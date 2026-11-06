// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: Save, exact publication and Session creation resume from the last acknowledged boundary.
import { api, createManagedSession, IdempotencyScope, ws } from "./api/client";
import type { AgentConfig, AgentConfigItem, CreateSessionRequest, PublishResult, Session } from "./api/types";
import { safeAgentVersion } from "./agent-versions";
import { text as uiText } from "../i18n";

/** The API route remains the sole Workspace authority across asynchronous writes. */
export function assertRequestWorkspace(scope: string): void {
  if (ws("/v1/") !== scope) throw new Error(uiText("Workspace changed. Return to the original Workspace to retry this operation."));
}

export interface PreparedAgentSessionAttempt {
  readonly id: string;
  readonly scope: string;
  readonly environment: string;
  readonly title: string;
  readonly identity: IdempotencyScope;
  readonly metadata?: Record<string, string>;
  readonly resourceRevision?: number;
  config?: AgentConfig;
  sourceRevision?: number;
  version?: number;
  request?: CreateSessionRequest;
  session?: Session;
}

/** One save → exact publication → Session path for model and MCP checks.
 * Publication owns validation. A retry resumes the last acknowledged boundary;
 * it never resaves after an unknown publish or republishes after an unknown
 * Session create. Even localized presentation fields are frozen in the request. */
export async function startPreparedAgentSession(attempt: PreparedAgentSessionAttempt): Promise<Session> {
  assertRequestWorkspace(attempt.scope);
  if (attempt.session) return attempt.session;
  if (!attempt.config) throw new Error(uiText("Agent configuration is unavailable"));
  if (attempt.sourceRevision === undefined) {
    const saved = await api.put<AgentConfigItem>(ws(`/v1/config/agents/${encodeURIComponent(attempt.id)}`), attempt.config);
    if (typeof saved.generation !== "number" || !safeAgentVersion(saved.generation)) throw new Error(uiText("Agent source revision is unavailable"));
    attempt.sourceRevision = saved.generation;
  }
  assertRequestWorkspace(attempt.scope);
  if (attempt.version === undefined) {
    const publication = await api.post<PublishResult>(ws(`/v1/config/agents/${encodeURIComponent(attempt.id)}/publish`), {
      source_revision: attempt.sourceRevision,
      ...(attempt.resourceRevision !== undefined ? { resource_revision: attempt.resourceRevision } : {}),
    });
    if (publication.source_revision !== attempt.sourceRevision) throw new Error(uiText("Agent publication does not match the saved source revision"));
    attempt.version = publication.source_revision;
  }
  assertRequestWorkspace(attempt.scope);
  attempt.request ??= {
    agent: { type: "agent", id: attempt.id, version: attempt.version },
    environment_id: attempt.environment, vault_ids: [], title: attempt.title,
    ...(attempt.metadata ? { metadata: attempt.metadata } : {}),
  };
  const session = await createManagedSession(attempt.request, attempt.identity);
  assertRequestWorkspace(attempt.scope);
  attempt.session = session;
  attempt.identity.complete();
  return session;
}
