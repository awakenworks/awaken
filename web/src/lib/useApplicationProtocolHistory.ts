// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: A read-only cache projection of the existing Session-bound protocol history.
import { useEffect, useState } from "react";
import type { ApplicationProtocol, ApplicationProtocolAccess } from "./api/application-protocol";

/** Both official clients load history through one scoped read lifecycle.
 * IO failures keep the local conversation and draft; retry performs only GET.
 * Callers suspend reads during a stream or an unresolved local tool decision,
 * so a delayed snapshot cannot overwrite newer local protocol input. */
export function useApplicationProtocolHistory<Message>(
  access: ApplicationProtocolAccess, protocol: ApplicationProtocol, enabled: boolean,
  apply: (messages: Message[]) => void,
) {
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState<{ owner: ApplicationProtocolAccess; protocol: ApplicationProtocol; ready: boolean; loading: boolean; error?: Error }>();
  useEffect(() => {
    if (!enabled) return;
    const controller = new AbortController();
    setState({ owner: access, protocol, ready: false, loading: true });
    void (async () => {
      const messages = await access.readMessages<Message>(protocol, controller.signal);
      if (controller.signal.aborted) return;
      apply(messages);
      setState({ owner: access, protocol, ready: true, loading: false });
    })().catch(cause => {
      if (!controller.signal.aborted) setState({ owner: access, protocol, ready: false, loading: false, error: cause instanceof Error ? cause : new Error(String(cause)) });
    });
    return () => controller.abort();
  }, [access, protocol, enabled, apply, attempt]);
  const current = state?.owner === access && state.protocol === protocol ? state : undefined;
  return { ready: current?.ready === true, error: current?.error, isFetching: enabled && current?.loading === true, refetch: () => setAttempt(value => value + 1) };
}
