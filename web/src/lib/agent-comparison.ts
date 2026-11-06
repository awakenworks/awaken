import { createManagedSession, IdempotencyScope } from "./api/client";
import type { AgentConfig, InputBinding, Session } from "./api/types";
import { draftPreviewSignature, registerDraftPreview, releaseDraftPreview, selectDraftPreviewAttempt } from "./draft-preview";
import { initialTaskSessionRequest } from "./quickstart-run";
import { safeAgentVersion } from "./agent-versions";

export interface AgentComparisonInput {
  draft: AgentConfig;
  resources: InputBinding[];
  published: { id: string; version: number };
  environmentId: string;
  task: string;
  titles: { draft: string; published: string };
}

type Side = { identity: IdempotencyScope; session?: Session };
export interface AgentComparisonAttempt {
  signature: string;
  input: AgentComparisonInput;
  previewId: string;
  registered: boolean;
  disposed: boolean;
  flight?: Promise<AgentComparisonResult>;
  draft: Side;
  published: Side;
}
export interface ComparisonSideResult { session?: Session; error?: Error }
export interface AgentComparisonResult { draft: ComparisonSideResult; published: ComparisonSideResult }

export function comparisonSignature(input: AgentComparisonInput): string {
  return JSON.stringify([draftPreviewSignature(input.draft, input.resources), input.published, input.environmentId, input.task]);
}

export function selectComparisonAttempt(current: AgentComparisonAttempt | undefined, input: AgentComparisonInput): AgentComparisonAttempt {
  const signature = comparisonSignature(input);
  if (current?.signature === signature) return current;
  if (!safeAgentVersion(input.published.version) || !input.published.id || !input.environmentId || !input.task.trim()) throw new Error("invalid_comparison_target");
  return {
    signature, input: structuredClone(input), previewId: selectDraftPreviewAttempt(undefined, signature).nextPreviewId,
    registered: false, disposed: false,
    draft: { identity: new IdempotencyScope("agent-comparison-draft") },
    published: { identity: new IdempotencyScope("agent-comparison-published") },
  };
}

/** Two independent existing creation commands, not an atomic comparison
 * aggregate. A side acknowledged once is never submitted again on setup retry.
 * Initial events make each first task atomic with its own Session creation. */
export async function executeAgentComparison(attempt: AgentComparisonAttempt): Promise<AgentComparisonResult> {
  if (attempt.flight) return attempt.flight;
  attempt.flight = executeSides(attempt).finally(() => {
    attempt.flight = undefined;
    if (attempt.disposed && attempt.registered) void releaseDraftPreview(attempt.previewId).catch(() => undefined);
  });
  return attempt.flight;
}

async function executeSides(attempt: AgentComparisonAttempt): Promise<AgentComparisonResult> {
  const input = attempt.input;
  const sides = await Promise.allSettled([
    (async () => {
      if (!attempt.registered) {
        await registerDraftPreview(attempt.previewId, input.draft, input.resources);
        attempt.registered = true;
      }
      if (!attempt.draft.session) {
        attempt.draft.session = await createManagedSession(initialTaskSessionRequest({
          agent: attempt.previewId, environmentId: input.environmentId, task: input.task, title: input.titles.draft,
        }), attempt.draft.identity);
        attempt.draft.identity.complete();
      }
      return attempt.draft.session;
    })(),
    (async () => {
      if (!attempt.published.session) {
        attempt.published.session = await createManagedSession(initialTaskSessionRequest({
          agent: { id: input.published.id, type: "agent", version: input.published.version },
          environmentId: input.environmentId, task: input.task, title: input.titles.published,
        }), attempt.published.identity);
        attempt.published.identity.complete();
      }
      return attempt.published.session;
    })(),
  ]);
  const result = (side: PromiseSettledResult<Session>): ComparisonSideResult => side.status === "fulfilled"
    ? { session: side.value } : { error: side.reason instanceof Error ? side.reason : new Error(String(side.reason)) };
  return { draft: result(sides[0]), published: result(sides[1]) };
}

/** Retire only the temporary executable projection, never either real Session
 * or its effects. A pending setup finishes through the same deferred cleanup. */
export function disposeAgentComparison(attempt: AgentComparisonAttempt) {
  attempt.disposed = true;
  if (attempt.registered && !attempt.flight) void releaseDraftPreview(attempt.previewId).catch(() => undefined);
}
