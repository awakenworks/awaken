// Web-standard BFF route handler (`Request -> Promise<Response>`) for issuing
// short-lived browser client tokens cleanly in Next.js, Hono, Workers, or Node.

import {
  AwakenServerClient,
  type AwakenServerClientOptions,
  type ClientTokenEndpoints,
  type ClientTokenOperation,
  type ClientTokenProtocol,
  type CreateClientSessionInput,
  type IssueClientTokenInput,
  type IssuedClientToken,
  type PatchSessionPermissionInput,
} from "./client.js";
import {
  AwakenApiError,
  AwakenValidationError,
  assertServerRuntime,
  type RuntimeEnvironmentProbe,
} from "./errors.js";

export interface AuthorizeClientTokenContext {
  readonly externalThreadId: string;
}

interface AuthorizeCommon {
  readonly protocols?: readonly ClientTokenProtocol[];
  readonly operations?: readonly ClientTokenOperation[];
  readonly expiresInSeconds?: number;
  readonly allowedOrigin?: string;
  readonly idempotencyKey?: string;
  /**
   * Optional per-Session permission narrowing overrides (mode, on_error,
   * allowlisted evaluator models, appended guidance, and deterministic/semantic
   * checks) applied fail-closed BEFORE returning the browser capability token.
   */
  readonly sessionPermission?: PatchSessionPermissionInput;
}

export type ClientTokenAuthorization =
  | (AuthorizeCommon & {
      readonly sessionId: string;
      readonly createSession?: undefined;
    })
  | (AuthorizeCommon & {
      readonly createSession: CreateClientSessionInput;
      readonly sessionId?: undefined;
    });

export interface BrowserClientTokenResponse {
  readonly access_token: string;
  readonly expires_at: string;
  readonly external_thread_id: string;
  readonly protocols: readonly string[];
  readonly operations: readonly string[];
  readonly endpoints: ClientTokenEndpoints;
  readonly session_id?: string;
}

export interface ClientTokenHandlerOptions {
  /** Reuse an existing server client, or provide baseUrl + apiKey directly. */
  readonly client?: AwakenServerClient;
  readonly baseUrl?: string;
  readonly apiKey?: string;
  readonly workspaceId?: string;
  readonly fetch?: typeof globalThis.fetch;
  readonly timeoutMs?: number;
  readonly runtimeProbe?: RuntimeEnvironmentProbe;
  /**
   * Application-owned end-user authorization & thread-to-session lookup.
   * Returning `null` or `undefined` refuses the request with HTTP 401 before
   * touching Awaken.
   */
  readonly authorize: (
    request: Request,
    context: AuthorizeClientTokenContext,
  ) =>
    | Promise<ClientTokenAuthorization | null | undefined>
    | ClientTokenAuthorization
    | null
    | undefined;
  /**
   * Called after `createSession` succeeds so your backend can durably persist
   * the `externalThreadId -> sessionId` relation before the browser sends turn 1.
   */
  readonly onSessionCreated?: (event: {
    readonly externalThreadId: string;
    readonly sessionId: string;
    readonly token: IssuedClientToken;
  }) => Promise<void> | void;
  /**
   * By default `session_id` is omitted from the browser response so internal
   * Managed Session ids remain server-private. Set `true` only if your UI
   * explicitly displays it.
   */
  readonly includeSessionId?: boolean;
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

function jsonResponse(
  status: number,
  body: unknown,
  extraHeaders?: Record<string, string>,
): Response {
  const headers = new Headers(extraHeaders);
  headers.set("Content-Type", "application/json");
  headers.set("Cache-Control", "no-store");
  return new Response(JSON.stringify(body), { status, headers });
}

function extractExternalThreadId(body: unknown): string | null {
  if (typeof body !== "object" || body === null) return null;
  const record = body as Record<string, unknown>;
  const candidate = record["external_thread_id"] ?? record["externalThreadId"];
  if (typeof candidate !== "string") return null;
  const trimmed = candidate.trim();
  return trimmed.length > 0 ? candidate : null;
}

function resolveClient(options: ClientTokenHandlerOptions): AwakenServerClient {
  if (options.client) return options.client;
  if (!options.baseUrl || !options.apiKey) {
    throw new AwakenValidationError(
      "createClientTokenHandler requires either `client` or both `baseUrl` and `apiKey`",
    );
  }
  const clientOpts: AwakenServerClientOptions = {
    baseUrl: options.baseUrl,
    apiKey: options.apiKey,
    ...(options.workspaceId === undefined ? {} : { workspaceId: options.workspaceId }),
    ...(options.fetch === undefined ? {} : { fetch: options.fetch }),
    ...(options.timeoutMs === undefined ? {} : { timeoutMs: options.timeoutMs }),
    ...(options.runtimeProbe === undefined ? {} : { runtimeProbe: options.runtimeProbe }),
  };
  return new AwakenServerClient(clientOpts);
}

/**
 * Create a Web-standard `POST` handler (`Request -> Promise<Response>`) for your
 * BFF / Next.js Route Handler / Hono route.
 *
 * - Rejects browser runtimes fail-closed;
 * - Enforces `POST`, validates JSON + `externalThreadId`, runs your `authorize`
 *   callback first (zero Awaken I/O on unauthorized requests);
 * - Coalesces concurrent duplicate `createSession` requests for the same
 *   `externalThreadId` in-process and forwards `Idempotency-Key` when supplied;
 * - Always responds with `Cache-Control: no-store` and never leaks `apiKey` or
 *   internal errors to the browser.
 */
export function createClientTokenHandler(
  options: ClientTokenHandlerOptions,
): (request: Request) => Promise<Response> {
  assertServerRuntime(options.runtimeProbe);
  const client = resolveClient(options);
  const inFlightCreates = new Map<string, Promise<IssuedClientToken>>();

  return async (request: Request): Promise<Response> => {
    assertServerRuntime(options.runtimeProbe);
    if (request.method !== "POST") {
      return jsonResponse(
        405,
        { error: "method_not_allowed", detail: "Use POST to issue a client token" },
        { Allow: "POST" },
      );
    }

    let parsedBody: unknown;
    try {
      parsedBody = await request.json();
    } catch {
      return jsonResponse(400, {
        error: "invalid_request",
        detail: "Request body must be valid JSON",
      });
    }

    const externalThreadId = extractExternalThreadId(parsedBody);
    if (externalThreadId === null) {
      return jsonResponse(400, {
        error: "invalid_request",
        detail: "external_thread_id (or externalThreadId) must be a non-empty string",
      });
    }

    let decision: ClientTokenAuthorization | null | undefined;
    try {
      decision = await options.authorize(request, { externalThreadId });
    } catch {
      return jsonResponse(500, {
        error: "authorization_error",
        detail: "Unable to authorize client token request",
      });
    }

    if (!decision) {
      return jsonResponse(401, {
        error: "unauthorized",
        detail: "Unauthorized client token request",
      });
    }

    const requestIdempotencyKey = request.headers.get("idempotency-key")?.trim() || undefined;
    const idempotencyKey = decision.idempotencyKey ?? requestIdempotencyKey;

    const issueInput: IssueClientTokenInput =
      decision.sessionId !== undefined
        ? {
            externalThreadId,
            sessionId: decision.sessionId,
            ...(decision.protocols === undefined ? {} : { protocols: decision.protocols }),
            ...(decision.operations === undefined ? {} : { operations: decision.operations }),
            ...(decision.expiresInSeconds === undefined
              ? {}
              : { expiresInSeconds: decision.expiresInSeconds }),
            ...(decision.allowedOrigin === undefined
              ? {}
              : { allowedOrigin: decision.allowedOrigin }),
          }
        : {
            externalThreadId,
            createSession: decision.createSession,
            ...(decision.protocols === undefined ? {} : { protocols: decision.protocols }),
            ...(decision.operations === undefined ? {} : { operations: decision.operations }),
            ...(decision.expiresInSeconds === undefined
              ? {}
              : { expiresInSeconds: decision.expiresInSeconds }),
            ...(decision.allowedOrigin === undefined
              ? {}
              : { allowedOrigin: decision.allowedOrigin }),
            ...(idempotencyKey === undefined ? {} : { idempotencyKey }),
          };

    const isCreate = decision.createSession !== undefined;
    let issued: IssuedClientToken;
    try {
      if (isCreate && idempotencyKey !== undefined) {
        // Coalesce concurrent identical create retries only under an explicit
        // caller-scoped idempotency key so distinct users can never share a flight.
        // Do NOT bind caller 1's personal AbortSignal into the shared upstream
        // flight, otherwise disconnecting caller 1 would abort coalesced caller 2.
        const flightKey = `${idempotencyKey}\0${externalThreadId}`;
        let flight = inFlightCreates.get(flightKey);
        if (!flight) {
          flight = (async () => {
            const minted = await client.issueClientToken(issueInput);
            if (decision.sessionPermission !== undefined) {
              await client.patchSessionPermission(
                minted.session_id,
                decision.sessionPermission,
              );
            }
            if (options.onSessionCreated) {
              await options.onSessionCreated({
                externalThreadId,
                sessionId: minted.session_id,
                token: minted,
              });
            }
            return minted;
          })();
          inFlightCreates.set(flightKey, flight);
          const cleanup = (): void => {
            if (inFlightCreates.get(flightKey) === flight) {
              inFlightCreates.delete(flightKey);
            }
          };
          flight.then(cleanup, cleanup);
        }
        issued = await raceWithSignal(flight, request.signal);
      } else if (isCreate) {
        issued = await client.issueClientToken(issueInput, {
          signal: request.signal,
        });
        if (decision.sessionPermission !== undefined) {
          await client.patchSessionPermission(
            issued.session_id,
            decision.sessionPermission,
            { signal: request.signal },
          );
        }
        if (options.onSessionCreated) {
          await options.onSessionCreated({
            externalThreadId,
            sessionId: issued.session_id,
            token: issued,
          });
        }
      } else {
        issued = await client.issueClientToken(issueInput, {
          signal: request.signal,
        });
        if (decision.sessionPermission !== undefined) {
          await client.patchSessionPermission(
            issued.session_id,
            decision.sessionPermission,
            { signal: request.signal },
          );
        }
      }
    } catch (error) {
      if (error instanceof AwakenValidationError) {
        return jsonResponse(422, {
          error: "invalid_request",
          detail: "Client token parameters are invalid",
        });
      }
      if (error instanceof AwakenApiError) {
        const mappedStatus =
          error.status === 404 || error.status === 409 || error.status === 422
            ? error.status
            : 502;
        return jsonResponse(mappedStatus, {
          error: "token_issuance_failed",
          detail: "Unable to issue client token",
        });
      }
      return jsonResponse(500, {
        error: "token_issuance_failed",
        detail: "Unable to issue client token",
      });
    }

    const browserPayload: BrowserClientTokenResponse = {
      access_token: issued.access_token,
      expires_at: issued.expires_at,
      external_thread_id: issued.external_thread_id,
      protocols: issued.protocols,
      operations: issued.operations,
      endpoints: issued.endpoints,
      ...(options.includeSessionId ? { session_id: issued.session_id } : {}),
    };
    return jsonResponse(200, browserPayload);
  };
}
