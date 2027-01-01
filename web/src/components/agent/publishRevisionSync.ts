// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: Pure publish-preparation revision reconciliation, FIFO actor mailbox, and typestate publish ticket; server CAS remains authoritative.
import type { AgentConfig } from "../../lib/api/types";

declare const VALIDATED_PUBLISH_TICKET_BRAND: unique symbol;

/**
 * Compile-time capability token proving a draft passed revision reconciliation
 * and server-side validation for a specific `(workspaceId, agentId, editEpoch)`.
 * `buildPublishPayload` accepts only this token so publish callers cannot
 * silently submit a stale `cfg.generation` from React state.
 */
export interface ValidatedPublishTicket {
  readonly [VALIDATED_PUBLISH_TICKET_BRAND]: true;
  readonly workspaceId: string;
  readonly agentId: string;
  readonly body: AgentConfig;
  readonly sourceRevision: number | undefined;
  readonly refreshedFromServer: boolean;
  readonly editEpoch: number;
  readonly refreshEpoch: number;
}

export interface PublishTicketInput {
  readonly workspaceId: string;
  readonly agentId: string;
  readonly body: AgentConfig;
  readonly sourceRevision: number | undefined;
  readonly refreshedFromServer: boolean;
  readonly editEpoch: number;
  readonly refreshEpoch: number;
}

export function mintValidatedPublishTicket(input: PublishTicketInput): ValidatedPublishTicket {
  return { ...input } as ValidatedPublishTicket;
}

export function buildPublishPayload(
  ticket: ValidatedPublishTicket,
  resourceRevision: number | undefined,
): { readonly source_revision: number | undefined; readonly resource_revision: number | undefined } {
  return {
    source_revision: ticket.sourceRevision,
    resource_revision: resourceRevision,
  };
}

/**
 * Single-writer FIFO async mailbox + monotonic OCC revision watermark per
 * `(workspaceId, agentId)`. Serializes Assistant draft refreshes and publish
 * preparations so concurrent operations cannot interleave, and prevents
 * out-of-order HTTP responses from regressing the observed server generation.
 */
export class DraftRevisionCoordinator {
  private tail: Promise<void> = Promise.resolve();
  private epoch = 0;
  private revisionWatermark: number | undefined = undefined;

  reset(): number {
    this.epoch += 1;
    this.revisionWatermark = undefined;
    return this.epoch;
  }

  currentEpoch(): number {
    return this.epoch;
  }

  observeRevision(revision: number | undefined): number | undefined {
    if (typeof revision === "number" && Number.isFinite(revision)) {
      this.revisionWatermark = this.revisionWatermark === undefined
        ? revision
        : Math.max(this.revisionWatermark, revision);
    }
    return this.revisionWatermark;
  }

  isStaleRevision(revision: number | undefined): boolean {
    return typeof revision === "number"
      && this.revisionWatermark !== undefined
      && revision < this.revisionWatermark;
  }

  watermark(): number | undefined {
    return this.revisionWatermark;
  }

  enqueue<T>(task: () => Promise<T>): Promise<T> {
    const run = this.tail.then(task, task);
    this.tail = run.then(() => undefined, () => undefined);
    return run;
  }
}

export interface ReconcileBeforePublishOptions {
  readonly agentId: string;
  readonly dirty: boolean;
  readonly savedDraftAvailable: boolean;
  readonly config: AgentConfig;
  readonly awaitInFlightRefresh?: () => Promise<void>;
  readonly getLatestConfig: () => AgentConfig;
  readonly isCurrent: () => boolean;
  readonly saveDirty: () => Promise<number | undefined>;
  readonly fetchSaved: () => Promise<AgentConfig>;
  readonly applySyncedConfig: (synced: AgentConfig) => void;
}

export type ReconcileBeforePublishOutcome =
  | { readonly status: "superseded" }
  | {
    readonly status: "ready";
    readonly body: AgentConfig;
    readonly sourceRevision: number | undefined;
    readonly refreshedFromServer: boolean;
  };

/**
 * Reconcile local Agent draft state against any concurrent saved draft update
 * (such as an in-flight or just-completed Console Assistant `admin_patch_agent`)
 * before validating and opening the explicit Publish confirmation modal.
 */
export async function reconcileDraftBeforePublish(
  options: ReconcileBeforePublishOptions,
): Promise<ReconcileBeforePublishOutcome> {
  if (options.awaitInFlightRefresh) {
    await options.awaitInFlightRefresh();
    if (!options.isCurrent()) return { status: "superseded" };
  }

  let current = options.getLatestConfig();
  if (options.dirty) {
    const savedGeneration = await options.saveDirty();
    if (!options.isCurrent()) return { status: "superseded" };
    current = options.getLatestConfig();
    const generation = savedGeneration ?? current.generation;
    const body = { ...current, id: options.agentId, generation };
    return { status: "ready", body, sourceRevision: generation, refreshedFromServer: false };
  }

  if (options.savedDraftAvailable) {
    const latest = await options.fetchSaved();
    if (!options.isCurrent()) return { status: "superseded" };
    const currentGen = current.generation;
    const latestGen = latest.generation;
    // Monotonicity guard: never downgrade a higher observed generation if an
    // out-of-order read returns a stale snapshot.
    if (typeof currentGen === "number" && typeof latestGen === "number" && latestGen < currentGen) {
      const body = { ...current, id: options.agentId, generation: currentGen };
      return {
        status: "ready",
        body,
        sourceRevision: currentGen,
        refreshedFromServer: false,
      };
    }
    if (latestGen !== currentGen) {
      const synced = { ...latest, id: options.agentId };
      options.applySyncedConfig(synced);
      return {
        status: "ready",
        body: synced,
        sourceRevision: synced.generation,
        refreshedFromServer: true,
      };
    }
    const body = { ...current, id: options.agentId, generation: latestGen ?? currentGen };
    return {
      status: "ready",
      body,
      sourceRevision: body.generation,
      refreshedFromServer: false,
    };
  }

  const body = { ...current, id: options.agentId };
  return { status: "ready", body, sourceRevision: body.generation, refreshedFromServer: false };
}
