// Typed server-only HTTP client for Awaken's backend client-token and sandbox control APIs.

import {
  AwakenApiError,
  AwakenValidationError,
  assertServerRuntime,
  type ProblemDetails,
  type RuntimeEnvironmentProbe,
} from "./errors.js";

export type ClientTokenProtocol = "ai-sdk" | "ag-ui";
export type ClientTokenOperation = "thread.run" | "thread.messages.read";

export const CLIENT_TOKEN_MAX_TTL_SECONDS = 900;

export type AgentRefInput =
  | string
  | {
      readonly id: string;
      readonly version?: number;
    };

export interface CreateClientSessionInput {
  readonly agent: AgentRefInput;
  readonly environmentId?: string;
  readonly title?: string;
  readonly metadata?: Readonly<Record<string, string>>;
}

interface IssueClientTokenCommon {
  readonly externalThreadId: string;
  readonly protocols?: readonly ClientTokenProtocol[];
  readonly operations?: readonly ClientTokenOperation[];
  readonly expiresInSeconds?: number;
  readonly idempotencyKey?: string;
}

export type IssueClientTokenInput =
  | (IssueClientTokenCommon & {
      readonly sessionId: string;
      readonly createSession?: undefined;
    })
  | (IssueClientTokenCommon & {
      readonly createSession: CreateClientSessionInput;
      readonly sessionId?: undefined;
    });

export interface ClientTokenEndpoints {
  readonly ai_sdk?: string;
  readonly ag_ui?: string;
}

export interface IssuedClientToken {
  readonly id: string;
  readonly object: "client_token";
  readonly token_type: "Bearer";
  readonly access_token: string;
  readonly expires_at: string;
  readonly session_id: string;
  readonly external_thread_id: string;
  readonly protocols: readonly string[];
  readonly operations: readonly string[];
  readonly endpoints: ClientTokenEndpoints;
}

export type SandboxSuspendState =
  | "unmaterialized"
  | "hibernated"
  | "suspending"
  | "resident"
  | "restoring";

export interface SessionSandboxSuspendResult {
  readonly sessionId: string;
  readonly sandboxState: SandboxSuspendState;
  readonly checkpointId?: string;
  /** True when HTTP 202 Accepted was returned (external worker finishing suspend). */
  readonly accepted: boolean;
}

export interface RequestOptions {
  readonly signal?: AbortSignal;
}

export interface AwakenServerClientOptions {
  readonly baseUrl: string;
  readonly apiKey: string;
  readonly workspaceId?: string;
  readonly fetch?: typeof globalThis.fetch;
  readonly timeoutMs?: number;
  /** Test seam for proving fail-closed browser detection without mutating globalThis. */
  readonly runtimeProbe?: RuntimeEnvironmentProbe;
}

function normalizeBaseUrl(raw: string): string {
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    throw new AwakenValidationError("baseUrl must be a valid http(s) URL");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new AwakenValidationError("baseUrl must use http or https");
  }
  if (parsed.username || parsed.password) {
    throw new AwakenValidationError("baseUrl must not embed credentials");
  }
  if (parsed.search || parsed.hash) {
    throw new AwakenValidationError("baseUrl must not include query or fragment");
  }
  return parsed.toString().replace(/\/+$/, "");
}

function requireNonEmpty(value: string, field: string): string {
  const trimmed = value.trim();
  if (!trimmed) {
    throw new AwakenValidationError(`${field} must not be empty`);
  }
  return value;
}

function validateIdempotencyKey(key: string): string {
  if (key.length === 0 || key.length > 255 || !/^[\x21-\x7e]+$/.test(key)) {
    throw new AwakenValidationError(
      "idempotencyKey must be 1 to 255 visible ASCII characters",
    );
  }
  return key;
}

function buildCreateClientTokenBody(input: IssueClientTokenInput): Record<string, unknown> {
  const externalThreadId = requireNonEmpty(input.externalThreadId, "externalThreadId");
  const hasSessionId = input.sessionId !== undefined;
  const hasCreateSession = input.createSession !== undefined;
  if (hasSessionId === hasCreateSession) {
    throw new AwakenValidationError(
      "specify exactly one of sessionId or createSession",
    );
  }

  const body: Record<string, unknown> = {
    external_thread_id: externalThreadId,
  };

  if (hasSessionId) {
    body["session_id"] = requireNonEmpty(input.sessionId, "sessionId");
  } else if (input.createSession) {
    const cs = input.createSession;
    const agent =
      typeof cs.agent === "string"
        ? requireNonEmpty(cs.agent, "createSession.agent")
        : {
            id: requireNonEmpty(cs.agent.id, "createSession.agent.id"),
            ...(cs.agent.version === undefined ? {} : { version: cs.agent.version }),
          };
    const createPayload: Record<string, unknown> = { agent };
    if (cs.environmentId !== undefined) {
      createPayload["environment_id"] = requireNonEmpty(
        cs.environmentId,
        "createSession.environmentId",
      );
    }
    if (cs.title !== undefined) createPayload["title"] = cs.title;
    if (cs.metadata !== undefined) createPayload["metadata"] = cs.metadata;
    body["create_session"] = createPayload;
  }

  if (input.protocols !== undefined) {
    if (input.protocols.length === 0) {
      throw new AwakenValidationError("protocols must not be empty");
    }
    body["protocols"] = [...input.protocols];
  }
  if (input.operations !== undefined) {
    if (input.operations.length === 0) {
      throw new AwakenValidationError("operations must not be empty");
    }
    body["operations"] = [...input.operations];
  }
  if (input.expiresInSeconds !== undefined) {
    if (
      !Number.isInteger(input.expiresInSeconds) ||
      input.expiresInSeconds <= 0 ||
      input.expiresInSeconds > CLIENT_TOKEN_MAX_TTL_SECONDS
    ) {
      throw new AwakenValidationError(
        `expiresInSeconds must be an integer between 1 and ${CLIENT_TOKEN_MAX_TTL_SECONDS}`,
      );
    }
    body["expires_in_seconds"] = input.expiresInSeconds;
  }
  return body;
}

function parseIssuedClientToken(status: number, value: unknown): IssuedClientToken {
  if (typeof value !== "object" || value === null) {
    throw new AwakenApiError(status, { detail: "malformed client token response" });
  }
  const obj = value as Record<string, unknown>;
  const endpoints = obj["endpoints"];
  const valid =
    typeof obj["id"] === "string" &&
    obj["object"] === "client_token" &&
    obj["token_type"] === "Bearer" &&
    typeof obj["access_token"] === "string" &&
    obj["access_token"].length > 0 &&
    typeof obj["expires_at"] === "string" &&
    Number.isFinite(Date.parse(obj["expires_at"])) &&
    typeof obj["session_id"] === "string" &&
    obj["session_id"].length > 0 &&
    typeof obj["external_thread_id"] === "string" &&
    Array.isArray(obj["protocols"]) &&
    Array.isArray(obj["operations"]) &&
    typeof endpoints === "object" &&
    endpoints !== null;
  if (!valid) {
    throw new AwakenApiError(status, { detail: "incomplete client token payload" });
  }
  return value as IssuedClientToken;
}

function parseSuspendResponse(
  status: number,
  value: unknown,
): SessionSandboxSuspendResult {
  if (typeof value !== "object" || value === null) {
    throw new AwakenApiError(status, { detail: "malformed sandbox suspend response" });
  }
  const obj = value as Record<string, unknown>;
  if (
    typeof obj["session_id"] !== "string" ||
    typeof obj["sandbox_state"] !== "string"
  ) {
    throw new AwakenApiError(status, { detail: "incomplete sandbox suspend payload" });
  }
  const checkpointId =
    typeof obj["checkpoint_id"] === "string" ? obj["checkpoint_id"] : undefined;
  return {
    sessionId: obj["session_id"],
    sandboxState: obj["sandbox_state"] as SandboxSuspendState,
    ...(checkpointId === undefined ? {} : { checkpointId }),
    accepted: status === 202,
  };
}

async function readProblem(response: Response): Promise<ProblemDetails> {
  try {
    const parsed: unknown = await response.json();
    if (typeof parsed === "object" && parsed !== null) {
      const record = parsed as Record<string, unknown>;
      return {
        ...(typeof record["type"] === "string" ? { type: record["type"] } : {}),
        ...(typeof record["title"] === "string" ? { title: record["title"] } : {}),
        ...(typeof record["status"] === "number" ? { status: record["status"] } : {}),
        ...(typeof record["detail"] === "string" ? { detail: record["detail"] } : {}),
      };
    }
  } catch {
    // Non-JSON upstream error falls through to status-only details.
  }
  return { status: response.status, title: response.statusText || `HTTP ${response.status}` };
}

export class AwakenServerClient {
  readonly #baseUrl: string;
  readonly #apiKey: string;
  readonly #workspaceId: string | undefined;
  readonly #fetch: typeof globalThis.fetch;
  readonly #timeoutMs: number | undefined;
  readonly #runtimeProbe: RuntimeEnvironmentProbe | undefined;

  constructor(options: AwakenServerClientOptions) {
    assertServerRuntime(options.runtimeProbe);
    this.#baseUrl = normalizeBaseUrl(options.baseUrl);
    this.#apiKey = requireNonEmpty(options.apiKey, "apiKey");
    this.#workspaceId =
      options.workspaceId === undefined
        ? undefined
        : requireNonEmpty(options.workspaceId, "workspaceId");
    this.#fetch = options.fetch ?? globalThis.fetch;
    if (typeof this.#fetch !== "function") {
      throw new AwakenValidationError("fetch implementation is required");
    }
    if (
      options.timeoutMs !== undefined &&
      (!Number.isFinite(options.timeoutMs) || options.timeoutMs <= 0)
    ) {
      throw new AwakenValidationError("timeoutMs must be a positive number");
    }
    this.#timeoutMs = options.timeoutMs;
    this.#runtimeProbe = options.runtimeProbe;
  }

  /**
   * Single authenticated backend transport. Enforces the server-runtime guard,
   * fail-closed redirects (`redirect: "error"`), and never leaks apiKey in errors.
   */
  async #request(
    method: "POST" | "DELETE",
    path: string,
    body?: Record<string, unknown>,
    extraHeaders?: Record<string, string>,
    options?: RequestOptions,
  ): Promise<Response> {
    assertServerRuntime(this.#runtimeProbe);
    const headers = new Headers(extraHeaders);
    headers.set("Authorization", `Bearer ${this.#apiKey}`);
    if (this.#workspaceId !== undefined) {
      headers.set("anthropic-workspace-id", this.#workspaceId);
    }
    if (body !== undefined) {
      headers.set("Content-Type", "application/json");
    }
    const signal = this.#composeSignal(options?.signal);
    const init: RequestInit = {
      method,
      headers,
      redirect: "error",
      cache: "no-store",
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      ...(signal === undefined ? {} : { signal }),
    };
    return this.#fetch(`${this.#baseUrl}${path}`, init);
  }

  #composeSignal(caller?: AbortSignal): AbortSignal | undefined {
    if (this.#timeoutMs === undefined) return caller;
    const timeout = AbortSignal.timeout(this.#timeoutMs);
    return caller ? AbortSignal.any([caller, timeout]) : timeout;
  }

  async issueClientToken(
    input: IssueClientTokenInput,
    options?: RequestOptions,
  ): Promise<IssuedClientToken> {
    const body = buildCreateClientTokenBody(input);
    const extraHeaders: Record<string, string> = {};
    if (input.idempotencyKey !== undefined) {
      extraHeaders["Idempotency-Key"] = validateIdempotencyKey(input.idempotencyKey);
    }
    const response = await this.#request(
      "POST",
      "/v1/awaken/client-tokens",
      body,
      extraHeaders,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    let parsed: unknown;
    try {
      parsed = await response.json();
    } catch {
      throw new AwakenApiError(response.status, {
        detail: "upstream returned non-JSON client token response",
      });
    }
    return parseIssuedClientToken(response.status, parsed);
  }

  async revokeClientToken(tokenId: string, options?: RequestOptions): Promise<void> {
    const id = requireNonEmpty(tokenId, "tokenId");
    const response = await this.#request(
      "DELETE",
      `/v1/awaken/client-tokens/${encodeURIComponent(id)}`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok && response.status !== 204) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    if (response.body) {
      await response.body.cancel().catch(() => undefined);
    }
  }

  async suspendSandbox(
    sessionId: string,
    options?: RequestOptions,
  ): Promise<SessionSandboxSuspendResult> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const response = await this.#request(
      "POST",
      `/v1/awaken/sessions/${encodeURIComponent(id)}/sandbox/suspend`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    let parsed: unknown;
    try {
      parsed = await response.json();
    } catch {
      throw new AwakenApiError(response.status, {
        detail: "upstream returned non-JSON sandbox suspend response",
      });
    }
    return parseSuspendResponse(response.status, parsed);
  }
}

export function createAwakenServerClient(
  options: AwakenServerClientOptions,
): AwakenServerClient {
  return new AwakenServerClient(options);
}
