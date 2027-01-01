// Browser-only access for the actual example and its integration-guide copies.
// The existing backend authorizes users and owns conversation -> Session mapping.
export type ApplicationProtocol = 'ai-sdk' | 'ag-ui';

export interface BrowserAccessOptions {
  protocol?: ApplicationProtocol;
  authorizationUrl?: string;
  protocolBase?: string;
  conversationId?: string;
  signal?: AbortSignal;
}

interface Grant {
  access_token: string;
  expires_at: string;
  thread_id: string;
  agent_id?: string;
}

export interface BrowserAccess<Message = unknown> {
  threadId: string;
  agentId: string | undefined;
  runUrl: string;
  agentUrl: string | undefined;
  messages: Message[];
  reconnectUrl(afterMessageId?: string): string;
  request(input: RequestInfo | URL, init?: RequestInit): Promise<Response>;
  readMessages(): Promise<Message[]>;
  stop(): Promise<void>;
}

function validGrant(value: unknown, protocol: ApplicationProtocol): value is Grant {
  return typeof value === 'object' && value !== null
    && 'access_token' in value && typeof value.access_token === 'string' && Boolean(value.access_token.trim())
    && 'thread_id' in value && typeof value.thread_id === 'string' && Boolean(value.thread_id.trim())
    && 'expires_at' in value && typeof value.expires_at === 'string'
    && Number.isFinite(Date.parse(value.expires_at)) && Date.parse(value.expires_at) > Date.now()
    && (!('agent_id' in value) || value.agent_id === undefined || (typeof value.agent_id === 'string' && Boolean(value.agent_id.trim())))
    && (protocol !== 'ag-ui' || ('agent_id' in value && typeof value.agent_id === 'string' && Boolean(value.agent_id.trim())));
}

function isSafeCrossOriginProtocolBase(base: URL, pageOrigin: string): boolean {
  if (base.origin === pageOrigin) return true;
  if (base.protocol === 'https:') return true;
  if (base.protocol === 'http:') {
    const host = base.hostname;
    return host === 'localhost' || host === '127.0.0.1' || host === '[::1]' || host === '::1';
  }
  return false;
}

/** Default demo uses /api/connection and its original /awaken proxy. Existing
 * apps explicitly supply their authenticated same-origin token endpoint,
 * protocol prefix (either a same-origin proxy path like `/awaken/v1/ai-sdk` or
 * a public hosted Awaken data-plane URL like `https://client.awaken.dev/v1/ai-sdk`),
 * and conversation id. That id is not a browser grant; the backend must authorize it.
 * Nothing here stores a service key, creates a Session or persists a transcript.
 */
export async function connectAwaken<Message = unknown>(options: BrowserAccessOptions = {}): Promise<BrowserAccess<Message>> {
  const protocol = options.protocol ?? 'ai-sdk';
  if (protocol !== 'ai-sdk' && protocol !== 'ag-ui') throw new Error('Unsupported application protocol');
  const origin = location.origin;
  const authorization = new URL(options.authorizationUrl ?? '/api/connection', origin);
  const base = new URL(options.protocolBase ?? `/awaken/v1/${protocol}`, origin);
  if (
    authorization.origin !== origin
    || !isSafeCrossOriginProtocolBase(base, origin)
    || base.username
    || base.password
    || base.search
    || base.hash
  ) {
    throw new Error('Unexpected authorization or protocol destination');
  }
  const protocolOrigin = base.origin;
  const prefix = base.pathname.replace(/\/+$/, '');
  if (!prefix.endsWith(`/v1/${protocol}`)) throw new Error('Unexpected protocol prefix');
  const conversationId = options.conversationId;
  const signal = options.signal;
  let grant: Grant | undefined;
  let issuing: Promise<Grant> | undefined;

  async function authorize(): Promise<Grant> {
    if (issuing) return issuing;
    issuing = (async () => {
      const response = await fetch(authorization, {
        method: 'POST', credentials: 'same-origin', cache: 'no-store', signal,
        ...(conversationId === undefined ? {} : {
          headers: { 'content-type': 'application/json' }, body: JSON.stringify({ conversationId }),
        }),
      });
      if (!response.ok) throw new Error(`Authorization failed (HTTP ${response.status})`);
      const next: unknown = await response.json();
      if (!validGrant(next, protocol)) throw new Error('Invalid application authorization');
      if (grant && (next.thread_id !== grant.thread_id || next.agent_id !== grant.agent_id)) {
        throw new Error('Conversation binding changed; reopen it explicitly');
      }
      grant = { access_token: next.access_token, expires_at: next.expires_at,
        thread_id: next.thread_id, agent_id: next.agent_id };
      return grant;
    })();
    try { return await issuing; } finally { issuing = undefined; }
  }

  const initial = await authorize();
  const threadId = initial.thread_id;
  const threadPath = `${prefix}/threads/${encodeURIComponent(threadId)}`;
  const runUrl = new URL(`${threadPath}/runs`, protocolOrigin).href;

  async function request(input: RequestInfo | URL, init: RequestInit = {}): Promise<Response> {
    const requestSignal = init.signal ?? signal;
    requestSignal?.throwIfAborted();
    const url = new URL(input instanceof Request ? input.url : String(input), protocolOrigin);
    if (url.origin !== protocolOrigin || !url.pathname.startsWith(`${prefix}/`)) {
      throw new Error('Unexpected protocol destination');
    }
    if (!grant || Date.parse(grant.expires_at) <= Date.now() + 30_000) await authorize();
    const submitted = grant?.access_token;
    const original = input instanceof Request ? input.clone() : input;
    const send = () => {
      if (!grant) throw new Error('Application authorization unavailable');
      const headers = new Headers(init.headers ?? (original instanceof Request ? original.headers : undefined));
      headers.set('Authorization', `Bearer ${grant.access_token}`);
      return fetch(original instanceof Request ? original.clone() : url, {
        ...init, headers, signal: requestSignal, credentials: 'omit', cache: 'no-store',
      });
    };
    const response = await send();
    if (response.status !== 401) return response;
    // Only this known authorization refusal repeats the same method/body. An
    // unknown transport outcome never creates a new message or automatic retry.
    if (response.body) await response.body.cancel();
    if (grant?.access_token === submitted) await authorize();
    requestSignal?.throwIfAborted();
    return send();
  }

  async function readMessages(): Promise<Message[]> {
    const response = await request(new URL(`${threadPath}/messages`, protocolOrigin));
    if (!response.ok) throw new Error(`History unavailable (HTTP ${response.status})`);
    const body: unknown = await response.json();
    if (typeof body !== 'object' || body === null || !('items' in body) || !Array.isArray(body.items)) {
      throw new Error('History did not contain messages');
    }
    // The protocol owns each message schema. This boundary preserves the actual
    // returned collection rather than introducing another message codec/cache.
    return body.items;
  }

  const messages = await readMessages();
  return {
    threadId, agentId: initial.agent_id, runUrl,
    agentUrl: initial.agent_id ? new URL(`${prefix}/agents/${encodeURIComponent(initial.agent_id)}`, protocolOrigin).href : undefined,
    messages, request, readMessages,
    reconnectUrl(afterMessageId) {
      const url = new URL(`${threadPath}/stream`, protocolOrigin);
      if (afterMessageId) url.searchParams.set('after', afterMessageId);
      return url.href;
    },
    async stop() {
      const response = await request(runUrl, { method: 'DELETE' });
      if (response.status !== 202) {
        if (response.body) await response.body.cancel().catch(() => undefined);
        throw new Error(`Stop refused: HTTP ${response.status}`);
      }
      const receipt: { id?: unknown; thread_id?: unknown } | undefined = await response.json().catch(() => undefined);
      if (typeof receipt?.id !== 'string' || !receipt.id.trim()
        || typeof receipt.thread_id !== 'string' || !receipt.thread_id.trim()) {
        throw new Error('Stop returned no receipt');
      }
    },
  };
}
