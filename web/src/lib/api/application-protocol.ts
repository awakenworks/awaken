// @formal surface requirement=protocol.ui_adapters.stream_projection
// @formal reason: This browser client borrows one Session-bound capability; the existing issuer and protocol guards remain authoritative.
import { ApiClientError, applicationProtocolFetch, issueApplicationAccessToken, type ApplicationAccessTokenRequest, type IssuedApplicationAccessToken } from "./client";

export type ApplicationProtocol = "ai-sdk" | "ag-ui";
export interface ApplicationProtocolBinding {
  readonly agentId: string;
  readonly threadId: string;
  readonly sessionId: string;
}

/** One grant shape for draft and published-version tests. Renewal changes only
 * the short-lived bearer, never the existing Session or external Thread. */
export function applicationProtocolAccessRequest(threadId: string, sessionId: string): ApplicationAccessTokenRequest {
  return {
    protocols: ["ai-sdk", "ag-ui"],
    operations: ["thread.run", "thread.messages.read"],
    thread_bindings: [{ external_thread_id: threadId, managed_session_id: sessionId }],
    expires_in_seconds: 900,
  };
}

function checkedToken(token: IssuedApplicationAccessToken): IssuedApplicationAccessToken {
  if (!token.access_token?.trim() || !Number.isFinite(Date.parse(token.expires_at))
    || Date.parse(token.expires_at) <= Date.now()
    || !["ai-sdk", "ag-ui"].every(protocol => token.protocols?.includes(protocol as ApplicationProtocol))
    || !["thread.run", "thread.messages.read"].every(operation => token.operations?.includes(operation as "thread.run" | "thread.messages.read"))) {
    throw new ApiClientError(401, "application_access_unavailable", "Session access could not be renewed. Keep this conversation and retry authorization.");
  }
  return token;
}

function replayable(input: RequestInfo | URL, init: RequestInit): boolean {
  if (init.signal?.aborted || input instanceof Request) return false;
  const method = (init.method ?? "GET").toUpperCase();
  return ["GET", "HEAD", "DELETE"].includes(method) ? init.body == null
    : method === "POST" && typeof init.body === "string";
}

/** The sole in-memory application capability for a test conversation. Both
 * official clients use this request boundary. It stores no service key, owns
 * no Run state, and never recreates a Session after expiry or an IO failure. */
export function createApplicationProtocolAccess(binding: ApplicationProtocolBinding, initial: IssuedApplicationAccessToken) {
  const identity = Object.freeze({ ...binding });
  let token = initial;
  let renewal: Promise<IssuedApplicationAccessToken> | undefined;
  let interruption: Promise<void> | undefined;
  const renew = (): Promise<IssuedApplicationAccessToken> => {
    if (renewal) return renewal;
    const pending = issueApplicationAccessToken(applicationProtocolAccessRequest(identity.threadId, identity.sessionId))
      .then(checkedToken).then(next => { token = next; return next; });
    renewal = pending;
    void pending.then(() => { if (renewal === pending) renewal = undefined; },
      () => { if (renewal === pending) renewal = undefined; });
    return pending;
  };
  const request = async (input: RequestInfo | URL, init: RequestInit = {}): Promise<Response> => {
    const assertActive = () => { if (init.signal?.aborted) throw init.signal.reason; };
    assertActive();
    // Expiry is checked at use, so an idle tab performs no background minting.
    // A still-running stream is not replayed by token renewal.
    const expiry = Date.parse(token.expires_at);
    if (!Number.isFinite(expiry) || expiry <= Date.now() + 30_000) await renew();
    assertActive();
    checkedToken(token);
    const submittedToken = token.access_token;
    const response = await applicationProtocolFetch(submittedToken, input, init);
    // Only an authentication refusal is known to precede Run admission.
    // Network errors, 403, 5xx and interrupted streams are never resubmitted.
    if (response.status !== 401 || !replayable(input, init)) return response;
    if (token.access_token === submittedToken) await renew();
    if (token.access_token === submittedToken) return response;
    if (response.body) await response.body.cancel().catch(() => undefined);
    return applicationProtocolFetch(token.access_token, input, init);
  };
  const interrupt = (protocol: ApplicationProtocol): Promise<void> => {
    if (interruption) return interruption;
    const pending = (async () => {
      const response = await request(`/v1/${protocol}/threads/${encodeURIComponent(identity.threadId)}/runs`, { method: "DELETE" });
      const receipt: { id?: unknown; thread_id?: unknown } | undefined = response.status === 202
        ? await response.json().catch(() => undefined) : undefined;
      if (typeof receipt?.id !== "string" || !receipt.id.trim() || receipt.thread_id !== identity.sessionId) {
        if (response.body && !response.bodyUsed) await response.body.cancel().catch(() => undefined);
        throw new ApiClientError(response.status, "application_stop_unconfirmed", "Stop was not confirmed. Keep observing the original Session and retry the stop request.");
      }
    })();
    interruption = pending;
    void pending.then(() => { if (interruption === pending) interruption = undefined; },
      () => { if (interruption === pending) interruption = undefined; });
    return pending;
  };
  const readMessages = async <Message>(protocol: ApplicationProtocol, signal?: AbortSignal): Promise<Message[]> => {
    const response = await request(`/v1/${protocol}/threads/${encodeURIComponent(identity.threadId)}/messages`, { signal });
    if (!response.ok) throw new ApiClientError(response.status, "application_history_unavailable", "Session history could not be read. Keep this conversation and retry the read.");
    const body = await response.json() as { items?: Message[] };
    if (!Array.isArray(body.items)) throw new Error("Session history returned an invalid message list.");
    return body.items;
  };
  return Object.freeze({ ...identity, request, interrupt, readMessages });
}

export type ApplicationProtocolAccess = ReturnType<typeof createApplicationProtocolAccess>;
