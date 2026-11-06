// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: Session event sends keep one immutable transport attempt per mutation.
/** The existing Session Events mutation's immutable transport attempt. Neither
 * read observations nor a different current Await can settle this receipt. */
import { ApiClientError, IdempotencyScope } from "../api/client";
import type { InboundEvent, SendEventsResponse } from "../api/types";

export interface ToolResponseScope { toolUseId: string; scope: string; decision: "allow" | "deny" }
/** Synchronous fence in the original hook's existing identity ref. Its attempt
 * is the SAME mutation variables object, never a second body or receipt. */
export interface SessionSendOwner { attempt?: SessionSend; promise?: Promise<SendEventsResponse> }
export interface SessionSend {
  readonly base: string;
  readonly queryKey: readonly unknown[];
  readonly request: { events: InboundEvent[] };
  readonly headers: Record<string, string>;
  readonly identity: IdempotencyScope;
  readonly toolResponse?: ToolResponseScope;
  uncertain: boolean;
}

export function captureSessionSend(base: string, queryKey: readonly unknown[], inbound: InboundEvent[], identity: IdempotencyScope, toolResponse?: ToolResponseScope, previous?: SessionSend): SessionSend {
  if (previous?.uncertain) throw new Error("The original submission is still unresolved.");
  const request = { events: structuredClone(inbound) };
  return { base, queryKey: [...queryKey], request, identity,
    headers: identity.headersFor(request), toolResponse: toolResponse ? { ...toolResponse } : undefined, uncertain: false };
}

export function retainedToolResponseScope(unknown: ToolResponseScope | true | undefined, toolUseId: string): string | undefined {
  return unknown && typeof unknown === "object" && unknown.toolUseId === toolUseId ? unknown.scope : undefined;
}

function performSessionSend(owner: SessionSendOwner, send: SessionSend, dispatch: (send: SessionSend) => Promise<SendEventsResponse>): Promise<SendEventsResponse> {
  owner.attempt = send;
  owner.promise = Promise.resolve().then(() => dispatch(send)).finally(() => {
    if (owner.attempt !== send) return;
    owner.promise = undefined;
    if (!send.uncertain) owner.attempt = undefined;
  });
  return owner.promise;
}

export function submitSessionSend(owner: SessionSendOwner, capture: () => SessionSend, dispatch: (send: SessionSend) => Promise<SendEventsResponse>): Promise<SendEventsResponse> {
  if (owner.attempt) return Promise.reject(new Error("The original submission is still unresolved."));
  return performSessionSend(owner, capture(), dispatch);
}

export function retrySessionSend(owner: SessionSendOwner, dispatch: (send: SessionSend) => Promise<SendEventsResponse>): Promise<SendEventsResponse> {
  if (owner.promise) return owner.promise;
  if (!owner.attempt?.uncertain) return Promise.reject(new Error("There is no original unconfirmed decision to retry."));
  return performSessionSend(owner, owner.attempt, dispatch);
}

function provenPreAdmissionRefusal(cause: unknown): boolean {
  // These exact Managed PEP envelopes come from Control's authentication and
  // permission guards before its Session handler. The Session Events admission
  // owner does not emit them. Other 4xx/5xx/IO/decode outcomes remain unknown;
  // a refusal on a later retry never disproves the first attempted commit.
  return cause instanceof ApiClientError
    && ((cause.status === 401 && cause.code === "authentication_error")
      || (cause.status === 403 && cause.code === "permission_error"));
}

export async function executeSessionSend(send: SessionSend, post: (path: string, body: { events: InboundEvent[] }, headers: Record<string, string>) => Promise<SendEventsResponse>): Promise<SendEventsResponse> {
  let result: SendEventsResponse;
  try {
    result = await post(`${send.base}/events`, send.request, send.headers);
    if (!result || typeof result !== "object" || Array.isArray(result)
      || (result.data !== undefined && !Array.isArray(result.data))) {
      throw new Error("The Session Events acknowledgement could not be decoded.");
    }
  } catch (cause) {
    const toolReply = send.request.events.some(event => event.type === "user.tool_confirmation"
      || event.type === "user.custom_tool_result" || event.type === "user.tool_result");
    if (toolReply && !provenPreAdmissionRefusal(cause)) send.uncertain = true;
    throw cause;
  }
  // The official response permits absent data. A decoded positive HTTP ACK
  // settles the transport even if subsequent history reconciliation fails.
  send.uncertain = false;
  send.identity.complete();
  return result;
}
