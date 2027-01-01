import { useChat, type UseChatHelpers } from "@ai-sdk/react";
import type { ClientTokenProvider } from "@awaken/client-auth";
import {
  DefaultChatTransport,
  getToolName,
  isDeepEqualData,
  isTextUIPart,
  isToolUIPart,
} from "ai";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  assistantTurnReadyToContinue,
  committedHistoryCanReplace,
  historyCoversReply,
} from "./messages.js";
import {
  agentMessageMetadataSchema,
  awakenDataPartSchemas,
  type AgentUIMessage,
  type AwakenTransientActivity,
} from "./schemas.js";

export const AWAKEN_CHAT_STREAM_THROTTLE_MS = 40;

export type AwakenChatHistoryStatus = "idle" | "loading" | "ready" | "error";

export interface AwakenChatContextMarkers {
  readonly marker: string;
  readonly closing: string;
}

export interface AwakenChatTransportConfig {
  /** Run endpoint URL (`POST` for turns, `DELETE` for durable stop). */
  readonly api: string;
  /** Committed history endpoint URL (defaults to replacing trailing `/runs` with `/messages`). */
  readonly messagesUrl?: string;
  /** Custom fetch carrying auth / renewal (defaults to `globalThis.fetch`). */
  readonly fetch?: typeof globalThis.fetch;
  /** Credentials mode for `DefaultChatTransport` (defaults to `"omit"`). */
  readonly credentials?: RequestCredentials;
  /** Override committed history reader. */
  readonly readMessages?: () => Promise<AgentUIMessage[]>;
  /** Override durable stop (`DELETE .../runs`). */
  readonly stopRun?: () => Promise<unknown>;
}

export interface UseAwakenChatOptions {
  /** Stable conversation scope identity. Changing it resets local submission fences. */
  readonly id?: string;
  /** Recommended: `@awaken/client-auth` provider for `aat_*` renewal and destination confinement. */
  readonly provider?: ClientTokenProvider;
  /** Alternative to `provider`: direct AI SDK transport endpoints and custom fetch/access. */
  readonly transport?: AwakenChatTransportConfig;
  /** Initial messages prior to authoritative history hydration. */
  readonly initialMessages?: readonly AgentUIMessage[];
  /** Automatically hydrate committed history on mount / scope change (default: `true`). */
  readonly hydrateHistory?: boolean;
  /**
   * Dynamic context producer evaluated at send time inside `prepareSendMessagesRequest`.
   * - If `contextMarkers` is provided and context is a string (or serialized object),
   *   appends a bounded trailing block to the user message text part.
   * - Otherwise attaches `context` to the JSON request body.
   */
  readonly getContext?: () => string | Record<string, unknown> | undefined;
  /** Optional markers for bounded user-channel context injection (matches `operatorDisplayMessages`). */
  readonly contextMarkers?: AwakenChatContextMarkers;
  /** Optional custom request body builder for `prepareSendMessagesRequest`. */
  readonly prepareBody?: (params: {
    readonly messages: readonly AgentUIMessage[];
    readonly currentMessage: AgentUIMessage | undefined;
    readonly context: string | Record<string, unknown> | undefined;
  }) => Record<string, unknown>;
  /** Automatically continue turns when approval responses are complete (default: `true`). */
  readonly autoContinueApprovals?: boolean;
  /** Browser-executed tool names that should auto-continue once their output is added. */
  readonly browserExecutedTools?: ReadonlySet<string> | readonly string[];
  /** Stream UI update throttle in ms (default: `40`). */
  readonly throttleMs?: number;
  /** Called after a turn completes. */
  readonly onFinish?: () => void;
  /** Called on transport or premature-EOF errors. */
  readonly onError?: (error: Error) => void;
  /** Called for any `data-*` part received on the stream. */
  readonly onData?: (part: { readonly type: string; readonly data: unknown }) => void;
}

export type UseAwakenChatResult = UseChatHelpers<AgentUIMessage> & {
  /** Latest transient `data-progress` or `data-activity` payload while a run is active. */
  readonly activity: AwakenTransientActivity | undefined;
  /** Current authoritative history hydration state. */
  readonly historyStatus: AwakenChatHistoryStatus;
  /** Last error encountered while reading authoritative history. */
  readonly historyError: Error | undefined;
  /** Explicitly reload messages from authoritative committed history. */
  readonly reloadHistory: () => Promise<AgentUIMessage[]>;
};

function deriveMessagesUrl(runsApi: string): string {
  if (runsApi.endsWith("/runs")) {
    return `${runsApi.slice(0, -"/runs".length)}/messages`;
  }
  return `${runsApi.replace(/\/+$/, "")}/messages`;
}

function appendBoundedContextToMessage(
  message: AgentUIMessage,
  context: string | Record<string, unknown>,
  markers: AwakenChatContextMarkers,
): AgentUIMessage {
  const serialized =
    typeof context === "string" ? context : JSON.stringify(context);
  if (!serialized.trim()) return message;
  const block = `${markers.marker}${serialized}${markers.closing}`;
  const lastTextIndex = (() => {
    for (let i = message.parts.length - 1; i >= 0; i -= 1) {
      const part = message.parts[i];
      if (part && isTextUIPart(part)) return i;
    }
    return -1;
  })();
  if (lastTextIndex >= 0) {
    const nextParts = message.parts.map((part, index) =>
      index === lastTextIndex && isTextUIPart(part)
        ? { ...part, text: `${part.text}\n\n${block}` }
        : part,
    );
    return { ...message, parts: nextParts };
  }
  return {
    ...message,
    parts: [...message.parts, { type: "text", text: block }],
  };
}

function normalizeBrowserToolSet(
  tools?: ReadonlySet<string> | readonly string[],
): ReadonlySet<string> | undefined {
  if (!tools) return undefined;
  if (tools instanceof Set) return tools;
  return new Set(tools);
}

/**
 * Unified Vercel AI SDK v7 / `@ai-sdk/react` v4 chat hook for Awaken:
 * - Integrates `@awaken/client-auth` (or custom transport/fetch)
 * - Hydrates authoritative committed history with `historyCoversReply` anti-rollback
 * - Sends explicit durable `DELETE .../runs` before local stream abort on `stop()`
 * - Auto-continues completed approval responses / browser-executed tools once per turn
 * - Dynamically injects context via `prepareSendMessagesRequest`
 * - Extracts transient `data-progress` and `data-activity` updates
 */
export function useAwakenChat(
  options: UseAwakenChatOptions,
): UseAwakenChatResult {
  const {
    id,
    provider,
    transport: transportConfig,
    initialMessages,
    hydrateHistory = true,
    getContext,
    contextMarkers,
    prepareBody,
    autoContinueApprovals = true,
    browserExecutedTools,
    throttleMs = AWAKEN_CHAT_STREAM_THROTTLE_MS,
    onFinish,
    onError,
    onData,
  } = options;

  const scope = id ?? transportConfig?.api ?? "awaken-chat";
  const [activity, setActivity] = useState<AwakenTransientActivity | undefined>(
    undefined,
  );
  const [historyStatus, setHistoryStatus] = useState<AwakenChatHistoryStatus>(
    hydrateHistory && (provider !== undefined || transportConfig !== undefined)
      ? "loading"
      : "idle",
  );
  const [historyError, setHistoryError] = useState<Error | undefined>(undefined);
  const [streamInterruption, setStreamInterruption] = useState<
    { readonly scope: string; readonly error: Error } | undefined
  >(undefined);

  // Refs for mutable callbacks & submission barrier so transport stays stable.
  const providerRef = useRef(provider);
  const transportConfigRef = useRef(transportConfig);
  const getContextRef = useRef(getContext);
  const contextMarkersRef = useRef(contextMarkers);
  const prepareBodyRef = useRef(prepareBody);
  const onFinishRef = useRef(onFinish);
  const onErrorRef = useRef(onError);
  const onDataRef = useRef(onData);

  const browserToolSet = useMemo(
    () => normalizeBrowserToolSet(browserExecutedTools),
    [browserExecutedTools],
  );

  const barrierRef = useRef({ scope, epoch: 0, active: false });
  useLayoutEffect(() => {
    providerRef.current = provider;
    transportConfigRef.current = transportConfig;
    getContextRef.current = getContext;
    contextMarkersRef.current = contextMarkers;
    prepareBodyRef.current = prepareBody;
    onFinishRef.current = onFinish;
    onErrorRef.current = onError;
    onDataRef.current = onData;
    if (barrierRef.current.scope !== scope) {
      barrierRef.current = {
        scope,
        epoch: barrierRef.current.epoch + 1,
        active: false,
      };
    }
  });

  const reportedSendErrorRef = useRef<
    { readonly scope: string; readonly error: Error } | undefined
  >(undefined);

  const submittedContinuationRef = useRef<{
    scope: string;
    fingerprint?: string;
  }>({ scope });

  const readAuthoritativeHistory = useCallback(async (): Promise<
    AgentUIMessage[]
  > => {
    const activeProvider = providerRef.current;
    if (activeProvider) {
      return activeProvider.readMessages<AgentUIMessage>("ai-sdk");
    }
    const cfg = transportConfigRef.current;
    if (!cfg) {
      return [];
    }
    if (cfg.readMessages) {
      return cfg.readMessages();
    }
    const fetchImpl = cfg.fetch ?? globalThis.fetch;
    const url = cfg.messagesUrl ?? deriveMessagesUrl(cfg.api);
    const response = await fetchImpl(url, {
      method: "GET",
      credentials: cfg.credentials ?? "omit",
    });
    if (!response.ok) {
      throw new Error(`History unavailable (HTTP ${response.status})`);
    }
    const payload: unknown = await response.json();
    if (Array.isArray(payload)) {
      return payload as AgentUIMessage[];
    }
    if (
      typeof payload === "object" &&
      payload !== null &&
      "items" in payload &&
      Array.isArray((payload as { items: unknown }).items)
    ) {
      return (payload as { items: AgentUIMessage[] }).items;
    }
    throw new Error("History response did not contain items");
  }, []);

  const protocolFetch = useCallback<typeof globalThis.fetch>(
    async (input, init) => {
      const activeProvider = providerRef.current;
      if (activeProvider) {
        return activeProvider.authorizedFetch(input, init);
      }
      const cfg = transportConfigRef.current;
      const fetchImpl = cfg?.fetch ?? globalThis.fetch;
      return fetchImpl(input, init);
    },
    [],
  );

  const prepareSendMessagesRequest = useCallback(
    async ({ messages }: { readonly messages: AgentUIMessage[] }) => {
      barrierRef.current = {
        scope,
        epoch: barrierRef.current.epoch + 1,
        active: true,
      };

      const activeProvider = providerRef.current;
      const resolvedApi = activeProvider
        ? await activeProvider.aiSdkUrl()
        : transportConfigRef.current?.api;

      const current = messages.at(-1);
      const idempotencyKey =
        current?.role === "user" ? current.id?.trim() : undefined;
      const context = getContextRef.current?.();

      let body: Record<string, unknown>;
      if (prepareBodyRef.current) {
        body = prepareBodyRef.current({
          messages,
          currentMessage: current,
          context,
        });
      } else {
        let outgoing = current;
        let bodyContext: string | Record<string, unknown> | undefined = context;
        if (
          outgoing &&
          outgoing.role === "user" &&
          context !== undefined &&
          contextMarkersRef.current
        ) {
          outgoing = appendBoundedContextToMessage(
            outgoing,
            context,
            contextMarkersRef.current,
          );
          bodyContext = undefined;
        }
        body = {
          messages: outgoing ? [outgoing] : [],
          ...(bodyContext !== undefined ? { context: bodyContext } : {}),
        };
      }

      return {
        ...(resolvedApi ? { api: resolvedApi } : {}),
        body,
        ...(idempotencyKey
          ? { headers: { "Idempotency-Key": idempotencyKey } }
          : {}),
      };
    },
    [scope],
  );

  const chatTransport = useMemo(
    () =>
      new DefaultChatTransport<AgentUIMessage>({
        api: transportConfig?.api ?? "/v1/ai-sdk/runs",
        credentials: transportConfig?.credentials ?? "omit",
        fetch: protocolFetch,
        prepareSendMessagesRequest,
      }),
    [
      prepareSendMessagesRequest,
      protocolFetch,
      transportConfig?.api,
      transportConfig?.credentials,
    ],
  );

  const sendAutomaticallyWhen = useCallback(
    ({ messages }: { readonly messages: AgentUIMessage[] }) => {
      if (submittedContinuationRef.current.scope !== scope) {
        submittedContinuationRef.current = { scope };
      }
      if (
        !assistantTurnReadyToContinue({
          messages,
          allowApprovals: autoContinueApprovals,
          ...(browserToolSet === undefined
            ? {}
            : { browserExecutedTools: browserToolSet }),
        })
      ) {
        return false;
      }
      const last = messages.at(-1);
      if (!last) return false;
      const decisionParts = last.parts
        .filter(
          (part) =>
            isToolUIPart(part) &&
            (part.state === "approval-responded" ||
              (browserToolSet?.has(getToolName(part)) === true &&
                (part.state === "output-available" ||
                  part.state === "output-error"))),
        )
        .map((part) => {
          if (!isToolUIPart(part)) return null;
          return [
            part.toolCallId,
            part.state,
            part.state === "approval-responded" ? part.approval : undefined,
            part.state === "output-available" ? part.output : part.errorText,
          ];
        });
      if (decisionParts.length === 0) return false;
      let fingerprint: string;
      try {
        fingerprint = JSON.stringify(decisionParts);
      } catch {
        return false;
      }
      if (submittedContinuationRef.current.fingerprint === fingerprint) {
        return false;
      }
      submittedContinuationRef.current = { scope, fingerprint };
      return true;
    },
    [autoContinueApprovals, browserToolSet, scope],
  );

  const shouldAutoContinue =
    autoContinueApprovals ||
    (browserToolSet !== undefined && browserToolSet.size > 0);

  const chat = useChat<AgentUIMessage>({
    id: scope,
    ...(initialMessages !== undefined
      ? { messages: [...initialMessages] }
      : {}),
    messageMetadataSchema: agentMessageMetadataSchema,
    dataPartSchemas: awakenDataPartSchemas,
    throttle: throttleMs,
    transport: chatTransport,
    ...(shouldAutoContinue ? { sendAutomaticallyWhen } : {}),
    onData: (part) => {
      if (part.type === "data-progress" || part.type === "data-activity") {
        setActivity(part.data as AwakenTransientActivity);
      }
      onDataRef.current?.({ type: part.type, data: part.data });
    },
    onFinish: (event) => {
      if (barrierRef.current.scope === scope) {
        barrierRef.current.active = false;
      }
      setActivity(undefined);

      const completedMessage = event?.message;
      const unfinishedContent =
        !event?.finishReason &&
        Boolean(
          completedMessage?.parts.some(
            (part) =>
              (part.type === "text" && part.state === "streaming") ||
              (isToolUIPart(part) && part.state === "input-streaming"),
          ),
        );

      if (
        (event?.isDisconnect || unfinishedContent) &&
        !event?.isAbort &&
        !event?.isError
      ) {
        const interruption = {
          scope,
          error: new Error(
            "Agent response ended before completion. Reload the conversation before retrying.",
          ),
        };
        reportedSendErrorRef.current = interruption;
        setStreamInterruption(interruption);
        onErrorRef.current?.(interruption.error);
      }

      if (
        event?.isError ||
        event?.isDisconnect ||
        event?.isAbort ||
        unfinishedContent ||
        !hydrateHistory
      ) {
        onFinishRef.current?.();
        return;
      }

      const reply = completedMessage ? structuredClone(completedMessage) : undefined;
      const userId = event?.messages
        ?.filter((message) => message.role === "user")
        .at(-1)?.id;
      const epoch = barrierRef.current.epoch;

      void readAuthoritativeHistory()
        .then((refreshed) => {
          const target = conversationRef.current;
          if (
            !reply ||
            target.scope !== scope ||
            barrierRef.current.active ||
            barrierRef.current.epoch !== epoch ||
            !historyCoversReply(refreshed, reply, userId)
          ) {
            return;
          }
          target.chat.setMessages((current) => {
            if (
              conversationRef.current.scope !== scope ||
              barrierRef.current.active ||
              barrierRef.current.epoch !== epoch ||
              !isDeepEqualData(current.at(-1), reply) ||
              current.filter((message) => message.role === "user").at(-1)?.id !==
                refreshed.filter((message) => message.role === "user").at(-1)?.id
            ) {
              return current;
            }
            return refreshed;
          });
        })
        .catch(() => undefined)
        .finally(() => {
          onFinishRef.current?.();
        });
    },
    onError: (error) => {
      if (barrierRef.current.scope === scope) {
        barrierRef.current.active = false;
      }
      setActivity(undefined);
      reportedSendErrorRef.current = { scope, error };
      onErrorRef.current?.(error);
    },
  });

  const conversationRef = useRef({ scope, chat });
  useLayoutEffect(() => {
    conversationRef.current = { scope, chat };
  });

  // Authoritative history hydration on mount / scope change with anti-rollback guard.
  useEffect(() => {
    if (!hydrateHistory || (!provider && !transportConfig)) {
      setHistoryStatus("idle");
      return;
    }
    let cancelled = false;
    const epoch = barrierRef.current.epoch;
    setHistoryStatus("loading");
    setHistoryError(undefined);

    void readAuthoritativeHistory()
      .then((hydrated) => {
        if (cancelled) return;
        setHistoryStatus("ready");
        if (barrierRef.current.active || barrierRef.current.epoch !== epoch) {
          return;
        }
        conversationRef.current.chat.setMessages((current) => {
          if (current.length === 0) return hydrated;
          return committedHistoryCanReplace(current, hydrated)
            ? hydrated
            : current;
        });
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setHistoryStatus("error");
        setHistoryError(err instanceof Error ? err : new Error(String(err)));
      });

    return () => {
      cancelled = true;
    };
  }, [hydrateHistory, provider, readAuthoritativeHistory, scope, transportConfig]);

  const reloadHistory = useCallback(async (): Promise<AgentUIMessage[]> => {
    setHistoryStatus("loading");
    setHistoryError(undefined);
    try {
      const hydrated = await readAuthoritativeHistory();
      setHistoryStatus("ready");
      conversationRef.current.chat.setMessages(hydrated);
      return hydrated;
    } catch (err: unknown) {
      const error = err instanceof Error ? err : new Error(String(err));
      setHistoryStatus("error");
      setHistoryError(error);
      throw error;
    }
  }, [readAuthoritativeHistory]);

  /**
   * Explicitly cancel the durable server run (`DELETE .../runs`) BEFORE
   * aborting the local SSE observer. If the server refuses stop, the local
   * stream stays attached and the error is surfaced.
   */
  const stop = useCallback(async () => {
    const activeProvider = providerRef.current;
    if (activeProvider) {
      await activeProvider.stop("ai-sdk");
    } else {
      const cfg = transportConfigRef.current;
      if (!cfg) {
        throw new Error("No provider or transport configured to stop the active run");
      }
      if (cfg.stopRun) {
        await cfg.stopRun();
      } else {
        const fetchImpl = cfg.fetch ?? globalThis.fetch;
        const response = await fetchImpl(cfg.api, {
          method: "DELETE",
          credentials: cfg.credentials ?? "omit",
        });
        if (!response.ok) {
          if (response.body) {
            await response.body.cancel().catch(() => undefined);
          }
          throw new Error(`Agent stop was refused (HTTP ${response.status})`);
        }
        if (response.body) {
          await response.body.cancel().catch(() => undefined);
        }
      }
    }
    await conversationRef.current.chat.stop();
    if (barrierRef.current.scope === scope) {
      barrierRef.current.active = false;
    }
    setActivity(undefined);
  }, [scope]);

  const dispatchMessage = chat.sendMessage;
  const sendMessage = useCallback(
    async (...args: Parameters<typeof dispatchMessage>) => {
      setStreamInterruption(undefined);
      const before = reportedSendErrorRef.current;
      await dispatchMessage(...args);
      const after = reportedSendErrorRef.current;
      if (after !== before && after?.scope === scope) {
        throw after.error;
      }
    },
    [dispatchMessage, scope],
  );

  const clearSdkError = chat.clearError;
  const clearError = useCallback(() => {
    setStreamInterruption(undefined);
    clearSdkError();
  }, [clearSdkError]);

  const combinedError =
    chat.error ??
    (streamInterruption?.scope === scope ? streamInterruption.error : undefined);

  return {
    ...chat,
    sendMessage,
    clearError,
    stop,
    error: combinedError,
    activity,
    historyStatus,
    historyError,
    reloadHistory,
  };
}
