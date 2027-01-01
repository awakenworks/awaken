// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Session stream query/cache updates are an unproved browser projection boundary.
// The live Session-log application hook: one committed history projection,
// generated-catalog SSE subscription, and official input mutation seam.

import { skipToken, useMutation, useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  MANAGED_SESSION_EVENT_TYPES,
  MANAGED_SESSION_PREVIEW_TYPES,
  EMPTY_LIVE_PREVIEW,
  countCommittedEventUpdates,
  isCommittedStreamEvent,
  managedSessionAdmission,
  managedSessionPresentationPhase,
  mergeCommittedEvents,
  projectManagedSessionRuntime,
  reduceLivePreview,
  type LivePreview,
  type ManagedSessionAdmission,
  type ManagedSessionRuntimePhase,
  type ManagedSessionRuntimeProjection,
  type ManagedSessionStatus,
  type ManagedStreamEvent,
} from "@awaken/managed-session-projection";
import { api, IdempotencyScope, openManagedEventSource } from "./api/client";
import type {
  InboundEvent,
  SendEventsResponse,
  SessionEvent,
} from "./api/types";
import { pairToolResults } from "./session-log";
import { useSessionExecutionEvidence, type SessionExecutionEvidence } from "./session-execution-evidence";
import { captureSessionSend, executeSessionSend, retrySessionSend, submitSessionSend, type SessionSend, type SessionSendOwner, type ToolResponseScope } from "./useSessionLog/send";

export interface SessionLog {
  /** Retained read metadata may preserve a draft's occurrence identity. A known
   * toolReviewError withholds response authority and displayed review values. */
  toolReviewEvidence?: SessionExecutionEvidence;
  toolReviewError?: Error | null;
  log: SessionEvent[];
  preview: LivePreview;
  results: Map<string, SessionEvent>;
  runtime: ManagedSessionRuntimeProjection;
  presentation: SessionLogPresentation;
  freshCount: number;
  applyPending: () => void;
  send: (events: InboundEvent[], toolResponse?: ToolResponseScope) => Promise<SendEventsResponse>;
  /** Original mutation variables own uncertainty, never current read data. */
  unknownToolResponse?: ToolResponseScope | true;
  retryOriginalToolResponse?: () => Promise<SendEventsResponse>;
  sendError: Error | null;
  loadError: Error | null;
  projectionError: Error | null;
  refetch: () => void;
}

export type SessionLogPresentationPhase = ManagedSessionRuntimePhase | "submitting";

/** One transient presentation over committed Runtime/Aggregate truth and the
 * existing Events POST mutation. This is derived data, never another pending or
 * lifecycle state owner. */
export interface SessionLogPresentation {
  phase: SessionLogPresentationPhase;
  admission: ManagedSessionAdmission;
  active: boolean;
  sending: boolean;
  needsRecovery: boolean;
  pendingToolIds: ReadonlySet<string>;
}

export interface SessionLogPresentationInput {
  runtime: ManagedSessionRuntimeProjection;
  sessionStatus?: ManagedSessionStatus;
  projectionHealthy: boolean;
  initialPreparation: boolean;
  sendPending: boolean;
}

export interface SessionLogOptions {
  /** Aggregate-owned status joined conservatively with Event truth. */
  sessionStatus?: ManagedSessionStatus;
  /** Poll and subscribe to SSE (default true). */
  live?: boolean;
  /** Open SSE when live; observers that only share the cache may disable it. */
  subscribe?: boolean;
  /** Apply committed SSE immediately instead of buffering it (default false). */
  followLive?: boolean;
}

function errorOf(cause: unknown): Error {
  return cause instanceof Error ? cause : new Error(String(cause));
}

export function sessionProjectionErrorKey(queryKey: readonly unknown[]): readonly unknown[] {
  return [...queryKey, "projection-error"];
}

function publishProjectionError(
  qc: QueryClient,
  queryKey: readonly unknown[],
  cause: unknown,
): Error {
  const error = errorOf(cause);
  qc.setQueryData<Error>(sessionProjectionErrorKey(queryKey), error);
  return error;
}

/**
 * Canonical application seam for committed HTTP/SSE receipts. It updates the
 * shared query projection synchronously and publishes immutable conflicts to
 * the same fail-closed health key before rethrowing.
 */
export function mergeCommittedSessionCache(
  qc: QueryClient,
  queryKey: readonly unknown[],
  incoming: readonly SessionEvent[],
  source: "observation" | "authoritative-history" = "observation",
): SessionEvent[] {
  try {
    const current = qc.getQueryData<SessionEvent[]>(queryKey) ?? [];
    const projected = mergeCommittedEvents(current, incoming, source);
    qc.setQueryData<SessionEvent[]>(queryKey, projected);
    // One existing health coordinate: undefined is unread, null is a complete
    // observation, Error is a retained immutable conflict. Live receipts cannot
    // certify an unread prefix, and a later read cannot erase a known conflict.
    const healthKey = sessionProjectionErrorKey(queryKey);
    if (source === "authoritative-history" && qc.getQueryData(healthKey) === undefined) {
      qc.setQueryData<null>(healthKey, null);
    }
    return projected;
  } catch (cause) {
    throw publishProjectionError(qc, queryKey, cause);
  }
}

/** Derive the single SessionLog presentation consumed by detail status,
 * Transcript, approval controls, and Stop/Recover. Terminal committed truth is
 * absorbing; a local submit overlays `submitting` only while nonterminal. */
export function projectSessionLogPresentation({
  runtime,
  sessionStatus,
  projectionHealthy,
  initialPreparation,
  sendPending,
}: SessionLogPresentationInput): SessionLogPresentation {
  const durablePhase = initialPreparation
    ? "idle"
    : managedSessionPresentationPhase(runtime, sessionStatus);
  const terminal = durablePhase === "terminated" || durablePhase === "deleted";
  const projectedAdmission = initialPreparation
    ? { canSendMessage: true, canResolveTools: false, canInterrupt: false }
    : managedSessionAdmission(runtime, sessionStatus, projectionHealthy);
  const admission = sendPending
    ? { canSendMessage: false, canResolveTools: false, canInterrupt: false }
    : projectedAdmission;
  return {
    phase: sendPending && !terminal ? "submitting" : durablePhase,
    admission,
    active: !terminal
      && (sendPending || durablePhase === "running" || durablePhase === "rescheduling"),
    sending: sendPending,
    needsRecovery: !terminal
      && !initialPreparation
      && (!projectionHealthy || runtime.pendingToolIds.size > 0),
    pendingToolIds: runtime.pendingToolIds,
  };
}

/** A worker-backed Session is initially reported as `rescheduling` until its
 * first user.message realizes the runtime. The API accepts that message. Only
 * a successfully loaded, proven-empty history may open this one transition;
 * established recovery and unresolved projection states remain fail-closed. */
export function isInitialManagedSessionPreparation(
  historyLoaded: boolean,
  historyLength: number,
  runtime: ManagedSessionRuntimeProjection,
  sessionStatus: ManagedSessionStatus | undefined,
): boolean {
  return historyLoaded
    && historyLength === 0
    && runtime.phase === "unknown"
    && sessionStatus === "rescheduling";
}

/**
 * Project any synchronous receipts, then keep the mutation pending until the
 * authoritative list reconciliation finishes. Missing optional `data` cannot
 * create an idle admission window between HTTP completion and refetch.
 */
export async function reconcileSessionSendResponse(
  qc: QueryClient,
  queryKey: readonly unknown[],
  result: SendEventsResponse,
  refetch: () => Promise<unknown>,
): Promise<void> {
  if (result.data) {
    try {
      mergeCommittedSessionCache(qc, queryKey, result.data);
    } catch { /* projection conflict is already published and remains denied */ }
  }
  await refetch();
}

/** Read-only consumers and the conversation share one complete history cache
 * and immutable-conflict boundary. This neither subscribes nor grants input. */
export function sessionHistoryQuery(qc: QueryClient, base: string, queryKey: readonly unknown[]) {
  return {
    queryKey,
    staleTime: 0,
    queryFn: async ({ signal }: { signal: AbortSignal }) => {
      const incoming = await api.getAll<SessionEvent>(`${base}/events`, signal);
      return mergeCommittedSessionCache(qc, queryKey, incoming, "authoritative-history");
    },
  };
}

/** An accepted input can remain unprocessed after its HTTP receipt while the
 * aggregate still reads idle. Keep the same authoritative history query alive
 * until that input settles; idle Sessions without work need no polling. */
export function sessionHistoryRefetchInterval(
  live: boolean,
  sessionStatus: ManagedSessionStatus | undefined,
  committed: readonly SessionEvent[] | undefined,
): number | false {
  if (live) return 5_000;
  if (sessionStatus === "terminated") return false;
  const runtime = projectManagedSessionRuntime(committed ?? []);
  if (runtime.phase === "terminated" || runtime.phase === "deleted") return false;
  return runtime.resolvingInputIds.size > 0 ? 5_000 : false;
}

export function useSessionLog(
  base: string,
  queryKey: readonly unknown[],
  options: SessionLogOptions = {},
): SessionLog {
  const { sessionStatus, live = true, subscribe = live, followLive = false } = options;
  const qc = useQueryClient();
  const [pending, setPending] = useState<SessionEvent[]>([]);
  const pendingRef = useRef<SessionEvent[]>([]);
  const [previewState, setPreviewState] = useState({ base, value: EMPTY_LIVE_PREVIEW });
  // One base-bound input owner: route reuse replaces, rather than duplicates,
  // the transport identity on layout commit so uncommitted concurrent renders
  // never reset the active session's idempotency scope.
  const sendIdentity = useRef<{ base: string; scope: IdempotencyScope } & SessionSendOwner>({
    base,
    scope: new IdempotencyScope("session-events"),
  });
  useLayoutEffect(() => {
    if (sendIdentity.current.base !== base) {
      sendIdentity.current.base = base;
      sendIdentity.current.scope = new IdempotencyScope("session-events");
    }
  }, [base]);
  const projectionErrorKey = sessionProjectionErrorKey(queryKey);
  const projectionHealth = useQuery<Error | null>({
    queryKey: projectionErrorKey,
    queryFn: skipToken,
    enabled: false,
  });
  const recordProjectionError = (cause: unknown) => {
    return publishProjectionError(qc, queryKey, cause);
  };

  useEffect(() => {
    // A hook instance can survive route changes. Buffered committed facts
    // belong to one Session and must never cross that boundary.
    pendingRef.current = [];
    setPending([]);
  }, [base]);

  const events = useQuery({
    // A receipt may seed this cache before mount. Its freshness is not evidence
    // that the complete ascending history has ever been observed.
    ...sessionHistoryQuery(qc, base, queryKey),
    refetchInterval: (query) => sessionHistoryRefetchInterval(live, sessionStatus, query.state.data),
  });
  const log = useMemo(() => events.data ?? [], [events.data]);

  useEffect(() => {
    if (!subscribe) return;
    const source = openManagedEventSource(
      `${base}/events/stream?event_deltas[]=agent.message&event_deltas[]=agent.thinking`,
    );
    setPreviewState({ base, value: EMPTY_LIVE_PREVIEW });
    const onAny = (raw: MessageEvent) => {
      let frame: ManagedStreamEvent;
      try {
        frame = JSON.parse(raw.data as string) as ManagedStreamEvent;
      } catch {
        return;
      }
      setPreviewState((current) => {
        const previous = current.base === base ? current.value : EMPTY_LIVE_PREVIEW;
        const next = reduceLivePreview(previous, frame);
        return current.base === base && next === previous ? current : { base, value: next };
      });
      if (!isCommittedStreamEvent(frame)) return;
      const committed = frame as SessionEvent;
      if (followLive) {
        try {
          mergeCommittedSessionCache(qc, queryKey, [committed]);
        } catch { /* merge seam already published the fail-closed conflict */ }
        return;
      }
      try {
        const current = qc.getQueryData<SessionEvent[]>(queryKey) ?? [];
        if (countCommittedEventUpdates(current, [committed]) === 0) return;
        const next = mergeCommittedEvents(pendingRef.current, [committed]);
        pendingRef.current = next;
        setPending(next);
      } catch (cause) {
        recordProjectionError(cause);
      }
    };
    for (const name of [...MANAGED_SESSION_EVENT_TYPES, ...MANAGED_SESSION_PREVIEW_TYPES]) {
      source.addEventListener(name, onAny);
    }
    source.onerror = () => {
      setPreviewState({ base, value: EMPTY_LIVE_PREVIEW });
      void qc.invalidateQueries({ queryKey });
    };
    return () => source.close();
  // `queryKey` is deliberately represented by `base`. Inline array identity
  // must not reopen SSE on every committed frame.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [base, followLive, qc, subscribe]);

  const pendingProjection = useMemo(() => {
    try {
      return { count: countCommittedEventUpdates(log, pending), error: null };
    } catch (cause) {
      return { count: 0, error: errorOf(cause) };
    }
  }, [log, pending]);
  useEffect(() => {
    if (pendingProjection.error) {
      qc.setQueryData<Error>(projectionErrorKey, pendingProjection.error);
    }
  // The query key is structurally represented by `base`; depending on the
  // caller's inline array would repeat the same health publication.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [base, pendingProjection.error, qc]);
  const projectionError = projectionHealth.data ?? pendingProjection.error;
  const loadError = projectionError
    ?? (events.error instanceof Error ? events.error : null);
  const runtime = useMemo(() => projectManagedSessionRuntime(log), [log]);
  const initialPreparation = isInitialManagedSessionPreparation(
    projectionHealth.data === null && loadError == null,
    log.length,
    runtime,
    sessionStatus,
  );
  const applyPending = () => {
    try {
      mergeCommittedSessionCache(qc, queryKey, pendingRef.current);
      pendingRef.current = [];
      setPending([]);
    } catch { /* merge seam already published the fail-closed conflict */ }
  };

  const sendMutation = useMutation({
    mutationFn: (send: SessionSend) => executeSessionSend(send, api.post<SendEventsResponse>),
    onSuccess: async (result, send) => {
      // Every late A receipt and reconciliation stays on A's captured key/path,
      // even if this mounted hook now displays B. The transport ACK has already
      // closed its key; a projection error must not reclassify it as uncertain.
      await reconcileSessionSendResponse(qc, send.queryKey, result,
        () => qc.refetchQueries({ queryKey: send.queryKey, exact: true }));
    },
  });
  const unknownSend = sendMutation.variables?.uncertain ? sendMutation.variables : undefined;
  const presentation = projectSessionLogPresentation({
    runtime,
    sessionStatus,
    projectionHealthy: projectionHealth.data === null && loadError == null,
    initialPreparation,
    sendPending: sendMutation.isPending || Boolean(unknownSend),
  });

  const results = useMemo(() => pairToolResults(log), [log]);
  const eventIds = useMemo(() => new Set(log.map((event) => event.id)), [log]);

  const toolReviews = useSessionExecutionEvidence(base, {
    includeToolReview: true,
    enabled: presentation.admission.canResolveTools && presentation.pendingToolIds.size > 0,
    refetchInterval: 2_500,
  });
  return {
    toolReviewEvidence: toolReviews.data,
    toolReviewError: toolReviews.error,
    log,
    preview: followLive && live && presentation.active && !loadError
      && previewState.base === base
      && !(previewState.value.eventId != null && eventIds.has(previewState.value.eventId))
      ? previewState.value : EMPTY_LIVE_PREVIEW,
    results,
    runtime,
    presentation,
    freshCount: pendingProjection.count,
    applyPending,
    send: (inbound, toolResponse) => submitSessionSend(sendIdentity.current!,
      () => captureSessionSend(base, queryKey, inbound, sendIdentity.current!.scope, toolResponse, sendMutation.variables),
      sendMutation.mutateAsync),
    unknownToolResponse: unknownSend ? unknownSend.toolResponse ?? true : undefined,
    retryOriginalToolResponse: unknownSend && !sendMutation.isPending
      ? () => retrySessionSend(sendIdentity.current!, sendMutation.mutateAsync) : undefined,
    sendError: sendMutation.error instanceof Error ? sendMutation.error : null,
    loadError,
    projectionError,
    refetch: () => { void events.refetch(); if (presentation.pendingToolIds.size) void toolReviews.refetch(); },
  };
}
