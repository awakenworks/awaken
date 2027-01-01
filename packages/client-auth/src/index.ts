// Browser-safe short-lived client-token lifecycle manager & allowlist-confined fetch.
//
// Never accepts or transmits AWAKEN_API_KEY. Obtains short-lived client tokens
// strictly from your application's backend (`tokenEndpoint`), renews them
// proactively before expiry (single-flight), retries once on HTTP 401, and
// confines `Authorization: Bearer <client_token>` strictly to the exact
// authorized AI SDK / AG-UI endpoints on `awakenBaseUrl`.

export interface ClientTokenEndpoints {
  readonly ai_sdk?: string;
  readonly ai_sdk_chat?: string;
  readonly ag_ui?: string;
  readonly attachments?: string;
}

export interface ClientTokenGrant {
  readonly access_token: string;
  readonly expires_at: string;
  readonly external_thread_id: string;
  readonly protocols: readonly string[];
  readonly operations: readonly string[];
  readonly endpoints: ClientTokenEndpoints;
}

export interface ClientTokenProviderOptions {
  /** Your application's backend endpoint (e.g. "/api/awaken/token"). */
  readonly tokenEndpoint: string;
  /** Awaken base URL (or same-origin proxy prefix) whose origin receives the token. */
  readonly awakenBaseUrl: string;
  /** Stable conversation id owned by your application. */
  readonly externalThreadId: string;
  /** Optional Idempotency-Key forwarded to your backend on initial token fetch. */
  readonly idempotencyKey?: string;
  /** Refresh token proactively this many ms before expires_at (default: 60_000). */
  readonly refreshBufferMs?: number;
  /** Internal timeout in ms for the shared tokenEndpoint fetch so a hung BFF never wedges inFlight (default: 15_000). */
  readonly tokenTimeoutMs?: number;
  /** Optional custom fetch implementation (defaults to globalThis.fetch). */
  readonly fetch?: typeof globalThis.fetch;
  /** Optional clock seam for deterministic expiry tests (defaults to Date.now). */
  readonly now?: () => number;
  /** Optional credentials mode when calling your own tokenEndpoint (default: "same-origin"). */
  readonly tokenCredentials?: RequestCredentials;
}

export type FrontendProtocol = "ai-sdk" | "ag-ui";

export interface AiSdkTransportOptions {
  readonly api: string;
  readonly fetch: typeof globalThis.fetch;
}

export interface AgUiAgentOptions {
  readonly url: string;
  readonly threadId: string;
  readonly fetch: typeof globalThis.fetch;
}

export interface StopRunReceipt {
  readonly id: string;
  readonly thread_id: string;
}

export interface ClientTokenProvider {
  /** Ensure a valid (non-expiring) grant via single-flight fetch / proactive renewal. */
  getGrant(options?: { readonly forceRefresh?: boolean; readonly signal?: AbortSignal }): Promise<ClientTokenGrant>;
  /**
   * Async header provider compatible with clients that accept per-request headers.
   * Prefer `authorizedFetch` (via `aiSdkTransportOptions()` / `agUiAgentOptions()`)
   * so renewal and 401 retry remain automatic for long-lived tabs (>15m).
   */
  headers(options?: { readonly signal?: AbortSignal }): Promise<Record<string, string>>;
  /**
   * Destination-confined `fetch` wrapper:
   * - Refuses any foreign origin or non-authorized route (blocks backend APIs like
   *   `/v1/sessions` or `/v1/awaken/sessions/.../sandbox/suspend` BEFORE I/O);
   * - Refuses redirects (`redirect: "error"`) and strips ambient cookies (`credentials: "omit"`);
   * - Proactively refreshes near expiry and retries at most once on HTTP 401.
   */
  authorizedFetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response>;
  /** Ready-to-pass constructor options for Vercel AI SDK `new DefaultChatTransport(...)`. */
  aiSdkTransportOptions(): Promise<AiSdkTransportOptions>;
  /** Ready-to-pass constructor options for AG-UI `new HttpAgent(...)` with auto-renewing fetch. */
  agUiAgentOptions(): Promise<AgUiAgentOptions>;
  /** Resolve full URL for the granted AI SDK runs endpoint (if granted). */
  aiSdkUrl(): Promise<string>;
  /** Resolve full URL for the granted AG-UI endpoint (if granted). */
  agUiUrl(): Promise<string>;
  /** Resolve full URL for the granted protocol-neutral attachments endpoint (if granted). */
  attachmentsUrl(): Promise<string>;
  /** Read committed message history for the bound thread via the selected protocol. */
  readMessages<Message = unknown>(protocol?: FrontendProtocol): Promise<Message[]>;
  /** Request durable cancellation of the active Run (`DELETE .../runs`) and verify receipt. */
  stop(protocol?: FrontendProtocol): Promise<StopRunReceipt>;
  /** Clear cached grant (e.g. on logout). */
  clear(): void;
}

const DEFAULT_REFRESH_BUFFER_MS = 60_000;

function normalizeOriginBase(raw: string): { readonly origin: string; readonly basePath: string; readonly baseHref: string } {
  const baseForRelative =
    typeof globalThis.location?.origin === "string" ? globalThis.location.origin : undefined;
  let parsed: URL;
  try {
    parsed = baseForRelative ? new URL(raw, baseForRelative) : new URL(raw);
  } catch {
    throw new Error("awakenBaseUrl must be a valid URL");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("awakenBaseUrl must use http or https");
  }
  if (parsed.username || parsed.password) {
    throw new Error("awakenBaseUrl must not embed credentials");
  }
  if (parsed.search || parsed.hash) {
    throw new Error("awakenBaseUrl must not include query or fragment");
  }
  const basePath = parsed.pathname.replace(/\/+$/, "");
  return {
    origin: parsed.origin,
    basePath,
    baseHref: `${parsed.origin}${basePath}`,
  };
}

function percentEncodeSegment(input: string): string {
  let encoded = "";
  const bytes = new TextEncoder().encode(input);
  for (const byte of bytes) {
    if (
      (byte >= 0x30 && byte <= 0x39) ||
      (byte >= 0x41 && byte <= 0x5a) ||
      (byte >= 0x61 && byte <= 0x7a) ||
      byte === 0x2d ||
      byte === 0x2e ||
      byte === 0x5f ||
      byte === 0x7e
    ) {
      encoded += String.fromCharCode(byte);
    } else {
      encoded += `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
    }
  }
  return encoded;
}

function normalizeGrantedEndpoint(
  raw: unknown,
  target: { readonly origin: string; readonly basePath: string },
): string | undefined {
  if (typeof raw !== "string" || raw.length === 0) return undefined;
  if (raw.startsWith("/")) {
    return raw;
  }
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    throw new Error("Client token endpoint URL is malformed");
  }
  if (parsed.origin !== target.origin || parsed.search || parsed.hash) {
    throw new Error(
      `Client token endpoint origin mismatch: refused ${parsed.origin}`,
    );
  }
  if (target.basePath.length > 0) {
    if (
      parsed.pathname !== target.basePath &&
      !parsed.pathname.startsWith(`${target.basePath}/`)
    ) {
      throw new Error("Client token endpoint path outside awakenBaseUrl");
    }
    return parsed.pathname.slice(target.basePath.length) || "/";
  }
  return parsed.pathname;
}

function validateGrant(
  value: unknown,
  expectedThreadId: string,
  nowMs: number,
  target: { readonly origin: string; readonly basePath: string },
): ClientTokenGrant {
  if (typeof value !== "object" || value === null) {
    throw new Error("Invalid client token payload");
  }
  const obj = value as Record<string, unknown>;
  const accessToken = obj["access_token"];
  const expiresAt = obj["expires_at"];
  const threadId = obj["external_thread_id"];
  const protocols = obj["protocols"];
  const operations = obj["operations"];
  const endpoints = obj["endpoints"];

  if (typeof accessToken !== "string" || !accessToken.trim()) {
    throw new Error("Client token payload is missing access_token");
  }
  if (typeof expiresAt !== "string" || !Number.isFinite(Date.parse(expiresAt))) {
    throw new Error("Client token payload has invalid expires_at");
  }
  if (Date.parse(expiresAt) <= nowMs) {
    throw new Error("Client token is already expired");
  }
  if (typeof threadId !== "string" || threadId !== expectedThreadId) {
    throw new Error("Client token thread binding changed");
  }
  if (!Array.isArray(protocols) || !Array.isArray(operations)) {
    throw new Error("Client token payload is missing protocols or operations");
  }
  if (typeof endpoints !== "object" || endpoints === null) {
    throw new Error("Client token payload is missing endpoints");
  }
  const ep = endpoints as Record<string, unknown>;
  const aiSdk = normalizeGrantedEndpoint(ep["ai_sdk"], target);
  const aiSdkChat = normalizeGrantedEndpoint(ep["ai_sdk_chat"], target);
  const agUi = normalizeGrantedEndpoint(ep["ag_ui"], target);
  let attachments: string | undefined;
  const rawAttachments = normalizeGrantedEndpoint(ep["attachments"], target);
  if (rawAttachments !== undefined) {
    const normalized = rawAttachments.replace(/\/+$/, "");
    if (
      normalized.startsWith("/") &&
      normalized.length > 1 &&
      !normalized.includes("?") &&
      !normalized.includes("#") &&
      !normalized.split("/").some((segment) => segment === "." || segment === "..")
    ) {
      attachments = normalized;
    }
  }
  if (!aiSdk && !aiSdkChat && !agUi) {
    throw new Error("Client token payload granted no frontend protocol endpoint");
  }
  return {
    access_token: accessToken,
    expires_at: expiresAt,
    external_thread_id: threadId,
    protocols: protocols.filter((p): p is string => typeof p === "string"),
    operations: operations.filter((o): o is string => typeof o === "string"),
    endpoints: {
      ...(aiSdk === undefined ? {} : { ai_sdk: aiSdk }),
      ...(aiSdkChat === undefined ? {} : { ai_sdk_chat: aiSdkChat }),
      ...(agUi === undefined ? {} : { ag_ui: agUi }),
      ...(attachments === undefined ? {} : { attachments }),
    },
  };
}

/**
 * Derive the closed set of pathnames permitted to receive this client token.
 * Every other path (including all backend/management APIs such as `/v1/sessions`,
 * `/v1/awaken/sessions/.../sandbox/suspend`, `/v1/config/*`, or foreign threads)
 * is refused before `fetch` is called.
 */
function allowedPathnames(basePath: string, grant: ClientTokenGrant): ReadonlySet<string> {
  const allowed = new Set<string>();
  const encodedTid = percentEncodeSegment(grant.external_thread_id);
  if (grant.endpoints.ai_sdk || grant.endpoints.ai_sdk_chat) {
    if (grant.endpoints.ai_sdk) allowed.add(`${basePath}${grant.endpoints.ai_sdk}`);
    if (grant.endpoints.ai_sdk_chat) allowed.add(`${basePath}${grant.endpoints.ai_sdk_chat}`);
    allowed.add(`${basePath}/v1/ai-sdk/chat`);
    allowed.add(`${basePath}/v1/ai-sdk/chat/${encodedTid}/stream`);
    allowed.add(`${basePath}/v1/ai-sdk/threads/${encodedTid}/runs`);
    allowed.add(`${basePath}/v1/ai-sdk/threads/${encodedTid}/messages`);
    allowed.add(`${basePath}/v1/ai-sdk/threads/${encodedTid}/children`);
    allowed.add(`${basePath}/v1/ai-sdk/threads/${encodedTid}/stream`);
  }
  if (grant.endpoints.ag_ui) {
    allowed.add(`${basePath}${grant.endpoints.ag_ui}`);
    allowed.add(`${basePath}/v1/ag-ui`);
    allowed.add(`${basePath}/v1/ag-ui/threads/${encodedTid}/messages`);
    allowed.add(`${basePath}/v1/ag-ui/threads/${encodedTid}/children`);
    allowed.add(`${basePath}/v1/ag-ui/threads/${encodedTid}/runs`);
  }
  if (grant.endpoints.attachments) {
    allowed.add(`${basePath}${grant.endpoints.attachments}`);
  }
  return allowed;
}

/**
 * Permit flat subagent child thread paths (`sthr_*`) for read/stream/stop
 * under the granted protocol(s). Server-side `application_guard` verifies that
 * the addressed `sthr_*` strictly belongs to this token's Managed Session.
 */
function isAllowedChildThreadDestination(
  basePath: string,
  pathname: string,
  method: string,
  grant: ClientTokenGrant,
): boolean {
  if (!pathname.startsWith(basePath)) return false;
  const rel = pathname.slice(basePath.length);
  const m = method.toUpperCase();
  const hasAiSdk = Boolean(grant.endpoints.ai_sdk || grant.endpoints.ai_sdk_chat);
  const hasAgUi = Boolean(grant.endpoints.ag_ui);
  if (hasAiSdk) {
    if ((m === "GET" || m === "HEAD") && /^\/v1\/ai-sdk\/(?:threads|chat)\/sthr_[A-Za-z0-9._-]+\/stream$/.test(rel)) {
      return true;
    }
    if ((m === "GET" || m === "HEAD") && /^\/v1\/ai-sdk\/threads\/sthr_[A-Za-z0-9._-]+\/messages$/.test(rel)) {
      return true;
    }
    if (m === "DELETE" && /^\/v1\/ai-sdk\/threads\/sthr_[A-Za-z0-9._-]+\/runs$/.test(rel)) {
      return true;
    }
  }
  if (hasAgUi) {
    if ((m === "GET" || m === "HEAD") && /^\/v1\/ag-ui\/threads\/sthr_[A-Za-z0-9._-]+\/messages$/.test(rel)) {
      return true;
    }
    if (m === "DELETE" && /^\/v1\/ag-ui\/threads\/sthr_[A-Za-z0-9._-]+\/runs$/.test(rel)) {
      return true;
    }
  }
  return false;
}

function isAllowedDestination(
  target: { readonly origin: string; readonly basePath: string },
  grant: ClientTokenGrant,
  resolved: URL,
  method: string,
): boolean {
  if (resolved.origin !== target.origin) {
    return false;
  }
  const allowed = allowedPathnames(target.basePath, grant);
  if (allowed.has(resolved.pathname)) {
    return true;
  }
  if (isAllowedChildThreadDestination(target.basePath, resolved.pathname, method, grant)) {
    return true;
  }
  if (grant.endpoints.attachments && method === "DELETE") {
    const attachmentsPrefix = `${target.basePath}${grant.endpoints.attachments}/`;
    if (resolved.pathname.startsWith(attachmentsPrefix)) {
      const resourceSegment = resolved.pathname.slice(attachmentsPrefix.length);
      if (
        resourceSegment.length > 0 &&
        !resourceSegment.includes("/") &&
        resourceSegment !== "." &&
        resourceSegment !== ".."
      ) {
        return true;
      }
    }
  }
  return false;
}

function raceWithSignal<T>(promise: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return promise;
  if (signal.aborted) {
    return Promise.reject(
      signal.reason ?? new DOMException("The operation was aborted.", "AbortError"),
    );
  }
  return new Promise<T>((resolve, reject) => {
    const onAbort = (): void => {
      reject(signal.reason ?? new DOMException("The operation was aborted.", "AbortError"));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (error: unknown) => {
        signal.removeEventListener("abort", onAbort);
        reject(error);
      },
    );
  });
}

export function createClientTokenProvider(
  options: ClientTokenProviderOptions,
): ClientTokenProvider {
  if (!options.externalThreadId.trim()) {
    throw new Error("externalThreadId must not be empty");
  }
  if (!options.tokenEndpoint.trim()) {
    throw new Error("tokenEndpoint must not be empty");
  }
  const target = normalizeOriginBase(options.awakenBaseUrl);
  const fetchImpl = options.fetch ?? globalThis.fetch;
  if (typeof fetchImpl !== "function") {
    throw new Error("fetch implementation is required");
  }
  const now = options.now ?? Date.now;
  const refreshBufferMs = options.refreshBufferMs ?? DEFAULT_REFRESH_BUFFER_MS;
  if (!Number.isFinite(refreshBufferMs) || refreshBufferMs < 0) {
    throw new Error("refreshBufferMs must be a non-negative number");
  }
  const tokenTimeoutMs = options.tokenTimeoutMs ?? 15_000;
  if (!Number.isFinite(tokenTimeoutMs) || tokenTimeoutMs <= 0) {
    throw new Error("tokenTimeoutMs must be a positive number");
  }
  const tokenCredentials = options.tokenCredentials ?? "same-origin";

  let cached: ClientTokenGrant | undefined;
  let inFlight: Promise<ClientTokenGrant> | undefined;

  async function refresh(signal?: AbortSignal): Promise<ClientTokenGrant> {
    signal?.throwIfAborted();
    // Never bind one caller's personal AbortSignal into the shared inFlight
    // token fetch; otherwise aborting caller A would poison sibling caller B.
    // Instead bind an independent internal timeout to the shared flight so a
    // stalled BFF cannot wedge inFlight forever, and let each caller race
    // against its own signal.
    if (!inFlight) {
      const flight = (async () => {
        const headers = new Headers({ "Content-Type": "application/json" });
        if (options.idempotencyKey && !cached) {
          headers.set("Idempotency-Key", options.idempotencyKey);
        }
        const timeoutSignal =
          typeof AbortSignal !== "undefined" && typeof AbortSignal.timeout === "function"
            ? AbortSignal.timeout(tokenTimeoutMs)
            : undefined;
        const response = await fetchImpl(options.tokenEndpoint, {
          method: "POST",
          headers,
          body: JSON.stringify({ external_thread_id: options.externalThreadId }),
          credentials: tokenCredentials,
          cache: "no-store",
          redirect: "error",
          ...(timeoutSignal === undefined ? {} : { signal: timeoutSignal }),
        });
        if (!response.ok) {
          throw new Error(`Client token issuance failed (HTTP ${response.status})`);
        }
        const parsed: unknown = await response.json();
        const next = validateGrant(parsed, options.externalThreadId, now(), target);
        cached = next;
        return next;
      })();
      inFlight = flight;
      const cleanup = (): void => {
        if (inFlight === flight) {
          inFlight = undefined;
        }
      };
      flight.then(cleanup, cleanup);
    }
    return raceWithSignal(inFlight, signal);
  }

  async function getGrant(opts?: {
    readonly forceRefresh?: boolean;
    readonly signal?: AbortSignal;
  }): Promise<ClientTokenGrant> {
    opts?.signal?.throwIfAborted();
    const needsRefresh =
      opts?.forceRefresh === true ||
      cached === undefined ||
      Date.parse(cached.expires_at) <= now() + refreshBufferMs;
    if (!needsRefresh && cached !== undefined) {
      return cached;
    }
    return refresh(opts?.signal);
  }

  async function authorizedFetch(
    input: RequestInfo | URL,
    init: RequestInit = {},
  ): Promise<Response> {
    const signal = init.signal ?? undefined;
    signal?.throwIfAborted();

    const grant = await getGrant({ ...(signal === undefined ? {} : { signal }) });
    const rawUrl = input instanceof Request ? input.url : String(input);
    let resolved: URL;
    try {
      resolved = new URL(rawUrl, `${target.origin}/`);
    } catch {
      throw new Error("Invalid destination URL");
    }

    const method = (
      init.method ?? (input instanceof Request ? input.method : "GET")
    ).toUpperCase();
    const assertAllowed = (activeGrant: ClientTokenGrant): void => {
      if (!isAllowedDestination(target, activeGrant, resolved, method)) {
        throw new Error(
          `Refused to send client token to unauthorized destination: ${resolved.origin}${resolved.pathname}`,
        );
      }
    };
    assertAllowed(grant);

    const original = input instanceof Request ? input.clone() : input;
    const send = (activeGrant: ClientTokenGrant): Promise<Response> => {
      const headers = new Headers(
        init.headers ?? (original instanceof Request ? original.headers : undefined),
      );
      headers.set("Authorization", `Bearer ${activeGrant.access_token}`);
      return fetchImpl(original instanceof Request ? original.clone() : resolved.href, {
        ...init,
        headers,
        credentials: "omit",
        cache: "no-store",
        redirect: "error",
      });
    };

    const firstToken = grant.access_token;
    const firstResponse = await send(grant);
    if (firstResponse.status !== 401) {
      return firstResponse;
    }

    // A ReadableStream body has already been disturbed on attempt 1 and cannot
    // be replayed. Invalidate the stale token so the caller's next call mints a
    // fresh grant, and surface the 401 cleanly instead of crashing with Body unusable.
    if (typeof ReadableStream !== "undefined" && init.body instanceof ReadableStream) {
      if (cached?.access_token === firstToken) {
        cached = undefined;
      }
      return firstResponse;
    }

    // Cancel stale body and perform at most one token refresh + retry.
    if (firstResponse.body) {
      await firstResponse.body.cancel().catch(() => undefined);
    }
    signal?.throwIfAborted();
    const renewed = await getGrant({
      forceRefresh: cached?.access_token === firstToken,
      ...(signal === undefined ? {} : { signal }),
    });
    assertAllowed(renewed);
    signal?.throwIfAborted();
    return send(renewed);
  }

  async function selectProtocol(
    grant: ClientTokenGrant,
    preferred?: FrontendProtocol,
  ): Promise<FrontendProtocol> {
    if (preferred === "ai-sdk") {
      if (!grant.endpoints.ai_sdk) throw new Error("Client token does not grant ai-sdk access");
      return "ai-sdk";
    }
    if (preferred === "ag-ui") {
      if (!grant.endpoints.ag_ui) throw new Error("Client token does not grant ag-ui access");
      return "ag-ui";
    }
    if (grant.endpoints.ai_sdk) return "ai-sdk";
    if (grant.endpoints.ag_ui) return "ag-ui";
    throw new Error("Client token granted no frontend protocol");
  }

  return {
    getGrant,
    async headers(opts) {
      const grant = await getGrant(opts);
      return { Authorization: `Bearer ${grant.access_token}` };
    },
    authorizedFetch,
    async aiSdkTransportOptions() {
      const grant = await getGrant();
      if (!grant.endpoints.ai_sdk) {
        throw new Error("Client token does not grant ai-sdk access");
      }
      return {
        api: `${target.baseHref}${grant.endpoints.ai_sdk}`,
        fetch: authorizedFetch,
      };
    },
    async agUiAgentOptions() {
      const grant = await getGrant();
      if (!grant.endpoints.ag_ui) {
        throw new Error("Client token does not grant ag-ui access");
      }
      return {
        url: `${target.baseHref}${grant.endpoints.ag_ui}`,
        threadId: grant.external_thread_id,
        fetch: authorizedFetch,
      };
    },
    async aiSdkUrl() {
      const grant = await getGrant();
      if (!grant.endpoints.ai_sdk) {
        throw new Error("Client token does not grant ai-sdk access");
      }
      return `${target.baseHref}${grant.endpoints.ai_sdk}`;
    },
    async agUiUrl() {
      const grant = await getGrant();
      if (!grant.endpoints.ag_ui) {
        throw new Error("Client token does not grant ag-ui access");
      }
      return `${target.baseHref}${grant.endpoints.ag_ui}`;
    },
    async attachmentsUrl() {
      const grant = await getGrant();
      if (!grant.endpoints.attachments) {
        throw new Error("Client token does not grant attachments access");
      }
      return `${target.baseHref}${grant.endpoints.attachments}`;
    },
    async readMessages<Message = unknown>(protocol?: FrontendProtocol): Promise<Message[]> {
      const grant = await getGrant();
      const selected = await selectProtocol(grant, protocol);
      const encodedTid = percentEncodeSegment(grant.external_thread_id);
      const url = `${target.baseHref}/v1/${selected}/threads/${encodedTid}/messages`;
      const response = await authorizedFetch(url, { method: "GET" });
      if (!response.ok) {
        throw new Error(`History unavailable (HTTP ${response.status})`);
      }
      const body: unknown = await response.json();
      if (typeof body !== "object" || body === null || !("items" in body) || !Array.isArray(body.items)) {
        throw new Error("History response did not contain items");
      }
      return body.items as Message[];
    },
    async stop(protocol?: FrontendProtocol): Promise<StopRunReceipt> {
      const grant = await getGrant();
      const selected = await selectProtocol(grant, protocol);
      const encodedTid = percentEncodeSegment(grant.external_thread_id);
      const url = `${target.baseHref}/v1/${selected}/threads/${encodedTid}/runs`;
      const response = await authorizedFetch(url, { method: "DELETE" });
      if (response.status !== 202) {
        if (response.body) await response.body.cancel().catch(() => undefined);
        throw new Error(`Stop refused (HTTP ${response.status})`);
      }
      const receipt: unknown = await response.json().catch(() => undefined);
      if (
        typeof receipt !== "object" ||
        receipt === null ||
        typeof (receipt as Record<string, unknown>)["id"] !== "string" ||
        !(receipt as Record<string, string>)["id"]?.trim() ||
        typeof (receipt as Record<string, unknown>)["thread_id"] !== "string" ||
        !(receipt as Record<string, string>)["thread_id"]?.trim()
      ) {
        throw new Error("Stop returned no durable receipt");
      }
      const typed = receipt as { readonly id: string; readonly thread_id: string };
      return { id: typed.id, thread_id: typed.thread_id };
    },
    clear() {
      cached = undefined;
    },
  };
}

export {
  deleteThreadAttachment,
  uploadThreadAttachment,
  type AttachmentProviderLike,
  type DeleteThreadAttachmentOptions,
  type ThreadAttachmentDelivery,
  type ThreadAttachmentReceipt,
  type UploadThreadAttachmentOptions,
} from "./attachments.js";
