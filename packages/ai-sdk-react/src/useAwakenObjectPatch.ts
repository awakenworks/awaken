import { useObject } from "@ai-sdk/react";
import type { DeepPartial } from "ai";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  aiPatchProposalSchema,
  type AiFieldPatch,
  type AiPatchProposal,
} from "./schemas.js";

function createAbortError(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

export const DEFAULT_AWAKEN_ASSIST_SUGGEST_API = "/v1/config/assist/suggest";

export interface AwakenObjectPatchRequest<TKey extends string = string> {
  /** Advisory kind (e.g. `"object_patch"` for domain-neutral downstream forms). */
  readonly kind?: string;
  /** Logical form or surface identifier (e.g. `"agent.editor"`, `"field.mission_studio"`). */
  readonly surface?: string;
  /** Optional free-text user instruction or refinement prompt. */
  readonly instruction?: string;
  /** Optional preset action id (e.g. `"polish"`, `"expand"`, `"concise"`). */
  readonly preset?: string;
  /** Current field values submitted for suggestion/optimization. */
  readonly fields: Readonly<Partial<Record<TKey, string>>> | Readonly<Record<string, unknown>>;
  /** Optional JSON Schema or field descriptor guiding `object_patch` output. */
  readonly field_schema?: Readonly<Record<string, unknown>>;
  /** Optional fields manually edited by the operator (protected from silent auto-selection). */
  readonly human_edited_fields?: readonly TKey[];
  /** Optional additional read-only context for the backend suggest endpoint. */
  readonly context?: Readonly<Record<string, unknown>>;
  /** Prior proposal forwarded during follow-up `refine(...)` turns. */
  readonly previousProposal?: AiPatchProposal<TKey>;
}

export interface UseAwakenObjectPatchOptions<TKey extends string = string> {
  /** Streaming structured-object endpoint (defaults to `"/v1/config/assist/suggest"`). */
  readonly api?: string;
  /** Optional shared `useObject` instance id. */
  readonly id?: string;
  /** Optional custom fetch implementation. */
  readonly fetch?: typeof globalThis.fetch;
  /** Optional request headers or async header resolver. */
  readonly headers?:
    | Record<string, string>
    | Headers
    | (() =>
        | Record<string, string>
        | Headers
        | Promise<Record<string, string> | Headers>);
  /** Optional credentials mode (defaults to `"same-origin"` in `useObject`). */
  readonly credentials?: RequestCredentials;
  /** Fallback source label when the response omits `sourceLabel`. */
  readonly sourceLabel?: string;
  /** Called once the stream completes with the validated proposal or error. */
  readonly onFinish?: (event: {
    readonly proposal: AiPatchProposal<TKey> | undefined;
    readonly error: Error | undefined;
  }) => void | Promise<void>;
  /** Called when the request fails. */
  readonly onError?: (error: Error) => void;
}

export interface UseAwakenObjectPatchResult<TKey extends string = string> {
  /** Normalized live (partial while streaming) or final `AiPatchProposal`. */
  readonly proposal: AiPatchProposal<TKey> | undefined;
  /** Raw `DeepPartial` object emitted by `@ai-sdk/react`'s `useObject`. */
  readonly rawObject: DeepPartial<AiPatchProposal<TKey>> | undefined;
  /** True while the structured patch stream is actively loading. */
  readonly isLoading: boolean;
  /** True after the latest submission completed with a schema-valid proposal. */
  readonly isComplete: boolean;
  /** Error from the most recent request, if any. */
  readonly error: Error | undefined;
  /** Start a new structured patch suggestion request. */
  readonly submit: (input: AwakenObjectPatchRequest<TKey>) => void;
  /** Refine the latest request with a follow-up instruction and previous proposal context. */
  readonly refine: (
    instruction: string,
    overrides?: Partial<AwakenObjectPatchRequest<TKey>>,
  ) => void;
  /** Re-run the most recent submission payload. */
  readonly retry: () => void;
  /** Abort the in-flight stream while keeping any partial proposal received so far. */
  readonly stop: () => void;
  /** Clear the current proposal and completion state. */
  readonly clear: () => void;
}

/**
 * Normalize a streaming `DeepPartial<AiPatchProposal>` into a clean
 * `AiPatchProposal` suitable for live preview rendering. Incomplete patches
 * lacking a non-empty `field` are skipped until their field key arrives.
 */
export function normalizePartialProposal<TKey extends string = string>(
  raw: DeepPartial<AiPatchProposal<TKey>> | undefined,
  fallbackSourceLabel?: string,
): AiPatchProposal<TKey> | undefined {
  if (!raw || typeof raw !== "object") return undefined;

  const patches: AiFieldPatch<TKey>[] = [];
  if (Array.isArray(raw.patches)) {
    for (const item of raw.patches) {
      if (!item || typeof item !== "object") continue;
      if (typeof item.field !== "string" || item.field.trim().length === 0) {
        continue;
      }
      const field = item.field as TKey;
      const label =
        typeof item.label === "string" && item.label.trim().length > 0
          ? item.label
          : item.field;
      const before = typeof item.before === "string" ? item.before : "";
      const after = typeof item.after === "string" ? item.after : "";
      const rawGuardrail = item.guardrail;
      const guardrail =
        rawGuardrail &&
        typeof rawGuardrail === "object" &&
        (rawGuardrail.severity === "ok" ||
          rawGuardrail.severity === "warn" ||
          rawGuardrail.severity === "blocked") &&
        typeof rawGuardrail.message === "string" &&
        rawGuardrail.message.length > 0
          ? {
              severity: rawGuardrail.severity,
              message: rawGuardrail.message,
              ...(typeof rawGuardrail.code === "string" && rawGuardrail.code.length > 0
                ? { code: rawGuardrail.code }
                : {}),
            }
          : undefined;
      patches.push({
        field,
        label,
        before,
        after,
        ...(typeof item.displayBefore === "string"
          ? { displayBefore: item.displayBefore }
          : {}),
        ...(typeof item.displayAfter === "string"
          ? { displayAfter: item.displayAfter }
          : {}),
        ...(typeof item.reason === "string" ? { reason: item.reason } : {}),
        ...(guardrail !== undefined ? { guardrail } : {}),
        ...(typeof item.defaultSelected === "boolean"
          ? { defaultSelected: item.defaultSelected }
          : {}),
      });
    }
  }

  const hasId = typeof raw.id === "string" && raw.id.trim().length > 0;
  const hasRationale =
    typeof raw.rationale === "string" && raw.rationale.trim().length > 0;
  if (!hasId && !hasRationale && patches.length === 0) {
    return undefined;
  }

  const sourceLabel =
    typeof raw.sourceLabel === "string" && raw.sourceLabel.trim().length > 0
      ? raw.sourceLabel
      : fallbackSourceLabel;

  return {
    id: hasId ? (raw.id as string) : "streaming-proposal",
    ...(typeof raw.rationale === "string" ? { rationale: raw.rationale } : {}),
    ...(sourceLabel !== undefined ? { sourceLabel } : {}),
    patches,
  };
}

/**
 * Stateless single-shot structured patch hook wrapping `@ai-sdk/react@^4`
 * stable `useObject` against `POST /v1/config/assist/suggest` (or a custom API).
 */
export function useAwakenObjectPatch<TKey extends string = string>(
  options: UseAwakenObjectPatchOptions<TKey> = {},
): UseAwakenObjectPatchResult<TKey> {
  const {
    api = DEFAULT_AWAKEN_ASSIST_SUGGEST_API,
    id,
    fetch,
    headers,
    credentials,
    sourceLabel,
    onFinish,
    onError,
  } = options;

  const [isComplete, setIsComplete] = useState(false);
  const [finalProposal, setFinalProposal] = useState<
    AiPatchProposal<TKey> | undefined
  >(undefined);

  const lastRequestRef = useRef<AwakenObjectPatchRequest<TKey> | undefined>(
    undefined,
  );
  const requestSeqRef = useRef(0);
  const completedSeqRef = useRef(0);
  const activeControllerRef = useRef<AbortController | null>(null);
  const fetchRef = useRef(fetch);
  const onFinishRef = useRef(onFinish);
  const onErrorRef = useRef(onError);
  useLayoutEffect(() => {
    fetchRef.current = fetch;
    onFinishRef.current = onFinish;
    onErrorRef.current = onError;
  });

  useEffect(() => {
    return () => {
      requestSeqRef.current += 1;
      activeControllerRef.current?.abort();
      activeControllerRef.current = null;
    };
  }, []);

  const guardedFetch = useCallback<typeof globalThis.fetch>(
    async (input, init) => {
      const seq = requestSeqRef.current;
      const baseFetch = fetchRef.current ?? globalThis.fetch;

      const controller = new AbortController();
      const upstreamSignal = init?.signal ?? undefined;
      if (upstreamSignal?.aborted) {
        controller.abort(upstreamSignal.reason);
      }
      const onUpstreamAbort = (): void => {
        controller.abort(upstreamSignal?.reason);
      };
      upstreamSignal?.addEventListener("abort", onUpstreamAbort, { once: true });

      if (
        activeControllerRef.current &&
        activeControllerRef.current !== controller
      ) {
        activeControllerRef.current.abort();
      }
      activeControllerRef.current = controller;

      const cleanup = (): void => {
        upstreamSignal?.removeEventListener("abort", onUpstreamAbort);
        if (activeControllerRef.current === controller) {
          activeControllerRef.current = null;
        }
      };

      if (seq !== requestSeqRef.current || controller.signal.aborted) {
        cleanup();
        throw createAbortError();
      }

      let response: Response;
      try {
        response = await baseFetch(input, {
          ...init,
          signal: controller.signal,
        });
      } catch (err: unknown) {
        cleanup();
        if (seq !== requestSeqRef.current || controller.signal.aborted) {
          throw createAbortError();
        }
        throw err;
      }

      if (seq !== requestSeqRef.current || controller.signal.aborted) {
        cleanup();
        if (response.body) {
          await response.body.cancel().catch(() => undefined);
        }
        throw createAbortError();
      }

      if (!response.body) {
        cleanup();
        completedSeqRef.current = seq;
        return response;
      }

      const sourceReader = response.body.getReader();
      const guardedBody = new ReadableStream<Uint8Array>({
        async pull(streamController) {
          if (seq !== requestSeqRef.current || controller.signal.aborted) {
            cleanup();
            await sourceReader.cancel().catch(() => undefined);
            streamController.error(createAbortError());
            return;
          }
          try {
            const { done, value } = await sourceReader.read();
            if (seq !== requestSeqRef.current || controller.signal.aborted) {
              cleanup();
              await sourceReader.cancel().catch(() => undefined);
              streamController.error(createAbortError());
              return;
            }
            if (done) {
              cleanup();
              completedSeqRef.current = seq;
              streamController.close();
              return;
            }
            streamController.enqueue(value);
          } catch (err: unknown) {
            cleanup();
            if (seq !== requestSeqRef.current || controller.signal.aborted) {
              streamController.error(createAbortError());
              return;
            }
            streamController.error(err);
          }
        },
        async cancel(reason) {
          cleanup();
          await sourceReader.cancel(reason).catch(() => undefined);
        },
      });

      return new Response(guardedBody, {
        status: response.status,
        statusText: response.statusText,
        headers: response.headers,
      });
    },
    [],
  );

  const objectHook = useObject({
    api,
    schema: aiPatchProposalSchema,
    ...(id !== undefined ? { id } : {}),
    fetch: guardedFetch,
    ...(headers !== undefined ? { headers } : {}),
    ...(credentials !== undefined ? { credentials } : {}),
    onFinish: ({ object, error }) => {
      if (completedSeqRef.current !== requestSeqRef.current) {
        return;
      }
      const normalized = object
        ? normalizePartialProposal<TKey>(
            object as unknown as DeepPartial<AiPatchProposal<TKey>>,
            sourceLabel,
          )
        : undefined;
      if (normalized && !error) {
        setFinalProposal(normalized);
        setIsComplete(true);
      } else {
        setIsComplete(false);
      }
      return onFinishRef.current?.({ proposal: normalized, error });
    },
    onError: (err) => {
      setIsComplete(false);
      onErrorRef.current?.(err);
    },
  });

  const rawObject = objectHook.object as unknown as
    | DeepPartial<AiPatchProposal<TKey>>
    | undefined;

  const streamingProposal = useMemo(
    () => normalizePartialProposal<TKey>(rawObject, sourceLabel),
    [rawObject, sourceLabel],
  );

  const proposal = isComplete && finalProposal ? finalProposal : streamingProposal;

  const startRequest = useCallback(
    (nextRequest: AwakenObjectPatchRequest<TKey>) => {
      requestSeqRef.current += 1;
      activeControllerRef.current?.abort();
      activeControllerRef.current = null;
      objectHook.stop();
      lastRequestRef.current = nextRequest;
      setIsComplete(false);
      setFinalProposal(undefined);
      objectHook.submit(nextRequest);
    },
    [objectHook],
  );

  const submit = useCallback(
    (input: AwakenObjectPatchRequest<TKey>) => {
      startRequest(input);
    },
    [startRequest],
  );

  const refine = useCallback(
    (
      instruction: string,
      overrides?: Partial<AwakenObjectPatchRequest<TKey>>,
    ) => {
      const prior = lastRequestRef.current;
      const fields = overrides?.fields ?? prior?.fields;
      if (!fields) {
        throw new Error(
          "Cannot refine before an initial submit unless overrides.fields is provided",
        );
      }
      const nextRequest: AwakenObjectPatchRequest<TKey> = {
        ...(prior ?? {}),
        ...(overrides ?? {}),
        fields,
        instruction,
        ...(proposal !== undefined ? { previousProposal: proposal } : {}),
      };
      startRequest(nextRequest);
    },
    [proposal, startRequest],
  );

  const retry = useCallback(() => {
    const prior = lastRequestRef.current;
    if (!prior) return;
    startRequest(prior);
  }, [startRequest]);

  const stop = useCallback(() => {
    activeControllerRef.current?.abort();
    activeControllerRef.current = null;
    objectHook.stop();
  }, [objectHook]);

  const clear = useCallback(() => {
    requestSeqRef.current += 1;
    activeControllerRef.current?.abort();
    activeControllerRef.current = null;
    setIsComplete(false);
    setFinalProposal(undefined);
    objectHook.clear();
  }, [objectHook]);

  return {
    proposal,
    rawObject,
    isLoading: objectHook.isLoading,
    isComplete,
    error: objectHook.error,
    submit,
    refine,
    retry,
    stop,
    clear,
  };
}
