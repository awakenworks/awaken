// Typed server-only HTTP client for Awaken's backend client-sessions,
// active model catalog, short-lived browser token, and sandbox control APIs.

import {
  AwakenApiError,
  AwakenValidationError,
  assertServerRuntime,
  type ProblemDetails,
  type RuntimeEnvironmentProbe,
} from "./errors.js";

export type ClientTokenProtocol = "ai-sdk" | "ag-ui";
export type ClientTokenOperation =
  | "thread.run"
  | "thread.messages.read"
  | "thread.attachments.upload";

export const CLIENT_TOKEN_MAX_TTL_SECONDS = 900;

export type AgentRefInput =
  | string
  | {
      readonly id: string;
      readonly version?: number;
    };

export interface ClientSessionOwner {
  readonly user_id?: string;
  readonly tenant_id?: string;
}

export interface ClientSessionAccessInput {
  readonly protocols?: readonly ClientTokenProtocol[];
  readonly operations?: readonly ClientTokenOperation[];
  readonly expiresInSeconds?: number;
  /** Optional exact canonical browser Origin (e.g. `https://app.example.com`) pinned onto the token. */
  readonly allowedOrigin?: string;
}

export interface CreateClientSessionInput {
  readonly agent: AgentRefInput;
  readonly environmentId?: string;
  readonly title?: string;
  readonly owner?: {
    readonly userId?: string;
    readonly tenantId?: string;
  };
  readonly metadata?: Readonly<Record<string, string>>;
  readonly resources?: readonly Readonly<Record<string, unknown>>[];
  readonly vaultIds?: readonly string[];
  readonly externalThreadId?: string;
  readonly policy?: Readonly<Record<string, unknown>>;
  readonly clientAccess?: ClientSessionAccessInput;
  readonly idempotencyKey?: string;
}

export interface ListClientSessionsQuery {
  readonly userId?: string;
  readonly tenantId?: string;
  readonly agentId?: string;
  readonly includeArchived?: boolean;
  readonly limit?: number;
  readonly cursor?: string;
}

export interface UpdateClientSessionInput {
  readonly title?: string | null;
  readonly metadata?: Readonly<Record<string, string | null>>;
  readonly idempotencyKey?: string;
}

export interface MintClientSessionTokenInput extends ClientSessionAccessInput {
  readonly externalThreadId?: string;
}

export interface ConfirmClientSessionToolInput {
  readonly toolUseId: string;
  readonly result: "allow" | "deny";
  readonly denyMessage?: string;
}

export interface GetClientSessionTraceQuery {
  readonly limit?: number;
}

interface IssueClientTokenCommon {
  readonly externalThreadId: string;
  readonly protocols?: readonly ClientTokenProtocol[];
  readonly operations?: readonly ClientTokenOperation[];
  readonly expiresInSeconds?: number;
  readonly allowedOrigin?: string;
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
  readonly ai_sdk_chat?: string;
  readonly ai_sdk_messages?: string;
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
  readonly allowed_origin?: string;
  readonly endpoints: ClientTokenEndpoints;
}

export interface ClientSessionView {
  readonly id: string;
  readonly object: "client_session";
  readonly agent_id: string;
  readonly environment_id: string;
  readonly status: string;
  readonly external_thread_id: string;
  readonly title?: string;
  readonly owner: ClientSessionOwner;
  readonly metadata: Readonly<Record<string, string>>;
  readonly created_at: string;
  readonly updated_at: string;
  readonly archived_at?: string | null;
  readonly usage?: Readonly<Record<string, unknown>>;
  readonly client_token?: IssuedClientToken;
}

export interface ListClientSessionsResult {
  readonly object: "list";
  readonly data: readonly ClientSessionView[];
  readonly next_cursor: string | null;
  readonly has_more: boolean;
}

export interface ClientSessionTraceToolCall {
  readonly tool_use_id: string;
  readonly name: string;
  readonly input: unknown;
  readonly processed_at?: string;
  readonly status: string;
}

export interface ClientSessionTrace {
  readonly session_id: string;
  readonly status: string;
  readonly event_count: number;
  readonly truncated: boolean;
  readonly next_page: string | null;
  readonly usage: Readonly<Record<string, unknown>>;
  readonly tool_calls: readonly ClientSessionTraceToolCall[];
  readonly events: readonly Readonly<Record<string, unknown>>[];
}

export interface CatalogModelOffering {
  readonly model_id: string;
  readonly provider_id?: string;
  readonly status: string;
  readonly [key: string]: unknown;
}

export interface AgentExtensionsView {
  readonly agent_id: string;
  readonly object: "awaken.agent_extensions";
  readonly version: number;
  readonly published: boolean;
  readonly publication_id?: string;
  readonly fingerprint?: string;
  readonly dry_run?: boolean;
  readonly changed?: boolean;
  readonly changed_fields?: readonly string[];
  readonly next_version?: number;
  readonly plugins: readonly string[];
  readonly plugin_config: Readonly<Record<string, unknown>>;
  readonly model_candidates: readonly unknown[];
  readonly max_steps: number | null;
  readonly context_policy: unknown;
  readonly delegation_limits: unknown;
  readonly recovery_policies: Readonly<Record<string, unknown>>;
  readonly compaction: unknown;
  readonly tool_exposure: unknown;
  readonly tool_discovery: unknown;
  readonly tool_patterns: readonly string[];
  readonly tool_overrides: readonly unknown[];
}

export interface PatchAgentExtensionsInput {
  readonly version?: number;
  readonly publish?: boolean;
  readonly dry_run?: boolean;
  readonly plugins?: readonly string[];
  readonly plugin_config?: Readonly<Record<string, unknown | null>>;
  readonly model_candidates?: readonly unknown[];
  readonly max_steps?: number | null;
  readonly context_policy?: unknown;
  readonly delegation_limits?: unknown;
  readonly recovery_policies?: Readonly<Record<string, unknown | null>>;
  readonly compaction?: unknown | null;
  readonly tool_exposure?: unknown;
  readonly tool_discovery?: unknown;
  readonly tool_patterns?: readonly string[];
  readonly tool_overrides?: readonly unknown[];
}

export interface GetAgentVersionOptions extends RequestOptions {
  /** Optional exact immutable version number (`?version=N`). */
  readonly version?: number;
}

export interface PutAgentSpecInput {
  readonly core: Readonly<Record<string, unknown>>;
  readonly extensions?: Readonly<Record<string, unknown>> | null;
  readonly expected_version?: number;
  readonly publish?: boolean;
  readonly dry_run?: boolean;
}

export interface AgentSpecView {
  readonly agent_id: string;
  readonly object: "awaken.agent_spec";
  readonly version: number;
  readonly published: boolean;
  readonly publication_id?: string;
  readonly fingerprint?: string;
  readonly updated_at?: string;
  readonly dry_run?: boolean;
  readonly valid?: boolean;
  readonly changed?: boolean;
  readonly changed_fields?: readonly string[];
  readonly next_version?: number;
  readonly core: Readonly<Record<string, unknown>>;
  readonly extensions: Readonly<Record<string, unknown>>;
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

export type SessionInheritedIdleMode =
  | "resident"
  | "checkpoint_and_release"
  | "unknown";

export interface SessionRetentionView {
  readonly object: "awaken.session_retention";
  readonly session_id: string;
  readonly idle_suspend_after_secs: number | null;
  readonly idle_archive_after_secs: number | null;
  readonly archived_delete_after_secs: number | null;
  readonly effective_idle_suspend_after_secs: number | null;
  readonly inherited_environment_idle_mode: SessionInheritedIdleMode;
  readonly inherited_environment_idle_suspend_after_secs: number | null;
}

export interface PatchSessionRetentionInput {
  /** Override idle Sandbox suspend delay in seconds, `null` to inherit Environment default, or omit to keep. */
  readonly idle_suspend_after_secs?: number | null;
  /** Auto-archive idle Session after N seconds (`session.terminated`), `null` to disable, or omit to keep. */
  readonly idle_archive_after_secs?: number | null;
  /** Auto-delete archived Session after N seconds (`session.deleted`), `null` to disable, or omit to keep. */
  readonly archived_delete_after_secs?: number | null;
}

export type AutoEvaluationMode =
  | "observing_only"
  | "system_one"
  | "llm"
  | "hybrid"
  | "disabled";

export type AutoErrorFallback = "indeterminate" | "deny";
export type EvaluatorBackendKind = "system_one" | "llm";
export type PermissionCheckEffect = "deny" | "ask";
export type PermissionCheckScope = "auto_only" | "all_allowed";

export interface SystemOneThresholds {
  readonly allow_min_prob?: number;
  readonly deny_min_prob?: number;
  readonly max_injection_prob?: number;
}

export interface EvaluatorBackendConfig {
  readonly kind: EvaluatorBackendKind;
  readonly model_ref: string;
  readonly timeout_ms?: number;
  readonly thresholds?: SystemOneThresholds;
}

export interface PermissionArgMatcher {
  readonly key?: string;
  readonly contains?: string;
  readonly glob?: string;
  readonly prefix?: string;
  readonly case_insensitive?: boolean;
}

export interface PermissionCheckRuleInput {
  readonly id: string;
  readonly match_tools?: readonly string[];
  readonly match_args?: readonly PermissionArgMatcher[];
  readonly prompt?: string;
  readonly effect: PermissionCheckEffect;
  readonly threshold?: number;
  readonly scope?: PermissionCheckScope;
}

export interface PatchSessionPermissionInput {
  readonly mode?: AutoEvaluationMode;
  readonly on_error?: AutoErrorFallback;
  readonly primary?: EvaluatorBackendConfig;
  readonly escalation?: EvaluatorBackendConfig;
  readonly guidance?: string;
  readonly checks?: readonly PermissionCheckRuleInput[];
}

export interface SessionPermissionView {
  readonly object: "awaken.session_permission";
  readonly session_id: string;
  readonly revision: number;
  readonly mode?: AutoEvaluationMode;
  readonly on_error?: AutoErrorFallback;
  readonly primary?: EvaluatorBackendConfig;
  readonly escalation?: EvaluatorBackendConfig;
  readonly guidance?: string;
  readonly checks: readonly PermissionCheckRuleInput[];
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

function normalizeAgentRef(agent: AgentRefInput, fieldPrefix: string): AgentRefInput {
  return typeof agent === "string"
    ? requireNonEmpty(agent, fieldPrefix)
    : {
        id: requireNonEmpty(agent.id, `${fieldPrefix}.id`),
        ...(agent.version === undefined ? {} : { version: agent.version }),
      };
}

function buildClientAccessPayload(
  access: ClientSessionAccessInput,
): Record<string, unknown> {
  const payload: Record<string, unknown> = {};
  if (access.protocols !== undefined) {
    if (access.protocols.length === 0) {
      throw new AwakenValidationError("protocols must not be empty");
    }
    payload["protocols"] = [...access.protocols];
  }
  if (access.operations !== undefined) {
    if (access.operations.length === 0) {
      throw new AwakenValidationError("operations must not be empty");
    }
    payload["operations"] = [...access.operations];
  }
  if (access.expiresInSeconds !== undefined) {
    if (
      !Number.isInteger(access.expiresInSeconds) ||
      access.expiresInSeconds <= 0 ||
      access.expiresInSeconds > CLIENT_TOKEN_MAX_TTL_SECONDS
    ) {
      throw new AwakenValidationError(
        `expiresInSeconds must be an integer between 1 and ${CLIENT_TOKEN_MAX_TTL_SECONDS}`,
      );
    }
    payload["expires_in_seconds"] = access.expiresInSeconds;
  }
  if (access.allowedOrigin !== undefined) {
    payload["allowed_origin"] = validateBrowserOriginInput(access.allowedOrigin);
  }
  return payload;
}

function validateBrowserOriginInput(raw: string): string {
  if (raw.trim() !== raw || raw.length === 0 || raw.length > 255) {
    throw new AwakenValidationError(
      "allowedOrigin must be a non-empty canonical origin up to 255 bytes",
    );
  }
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    throw new AwakenValidationError("allowedOrigin must be an absolute HTTPS or loopback HTTP origin");
  }
  const isLoopbackHttp =
    parsed.protocol === "http:" &&
    (parsed.hostname === "localhost" ||
      parsed.hostname === "127.0.0.1" ||
      parsed.hostname === "[::1]" ||
      parsed.hostname.startsWith("127."));
  if (parsed.protocol !== "https:" && !isLoopbackHttp) {
    throw new AwakenValidationError("allowedOrigin must use HTTPS or loopback HTTP");
  }
  if (
    parsed.username ||
    parsed.password ||
    parsed.search ||
    parsed.hash ||
    parsed.pathname !== "/" ||
    raw !== parsed.origin
  ) {
    throw new AwakenValidationError(
      `allowedOrigin must be exact canonical origin ${parsed.origin}`,
    );
  }
  return raw;
}

function buildCreateClientSessionBody(
  input: CreateClientSessionInput,
  fieldPrefix = "agent",
): Record<string, unknown> {
  const body: Record<string, unknown> = {
    agent: normalizeAgentRef(input.agent, fieldPrefix),
  };
  if (input.environmentId !== undefined) {
    body["environment_id"] = requireNonEmpty(
      input.environmentId,
      `${fieldPrefix === "agent" ? "" : "createSession."}environmentId`,
    );
  }
  if (input.title !== undefined) body["title"] = input.title;
  if (input.owner !== undefined) {
    const owner: Record<string, string> = {};
    if (input.owner.userId !== undefined) {
      owner["user_id"] = requireNonEmpty(input.owner.userId, "owner.userId");
    }
    if (input.owner.tenantId !== undefined) {
      owner["tenant_id"] = requireNonEmpty(input.owner.tenantId, "owner.tenantId");
    }
    if (Object.keys(owner).length > 0) {
      body["owner"] = owner;
    }
  }
  if (input.metadata !== undefined) body["metadata"] = input.metadata;
  if (input.resources !== undefined) body["resources"] = [...input.resources];
  if (input.vaultIds !== undefined) body["vault_ids"] = [...input.vaultIds];
  if (input.externalThreadId !== undefined) {
    body["external_thread_id"] = requireNonEmpty(
      input.externalThreadId,
      "externalThreadId",
    );
  }
  if (input.policy !== undefined) body["policy"] = input.policy;
  if (input.clientAccess !== undefined) {
    body["client_access"] = buildClientAccessPayload(input.clientAccess);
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

function parseClientSessionView(status: number, value: unknown): ClientSessionView {
  if (typeof value !== "object" || value === null) {
    throw new AwakenApiError(status, { detail: "malformed client session response" });
  }
  const obj = value as Record<string, unknown>;
  if (
    typeof obj["id"] !== "string" ||
    obj["id"].length === 0 ||
    typeof obj["external_thread_id"] !== "string"
  ) {
    throw new AwakenApiError(status, { detail: "incomplete client session payload" });
  }
  if (obj["client_token"] !== undefined) {
    parseIssuedClientToken(status, obj["client_token"]);
  }
  return value as ClientSessionView;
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

const SESSION_RETENTION_MAX_SECS = 31_536_000;

function validateOptionalRetentionSecs(
  field: string,
  value: number | null | undefined,
): void {
  if (value === undefined || value === null) {
    return;
  }
  if (
    typeof value !== "number" ||
    !Number.isInteger(value) ||
    value < 1 ||
    value > SESSION_RETENTION_MAX_SECS
  ) {
    throw new AwakenValidationError(
      `${field} must be an integer between 1 and ${SESSION_RETENTION_MAX_SECS} seconds, or null`,
    );
  }
}

function parseSessionRetentionResponse(
  status: number,
  value: unknown,
): SessionRetentionView {
  if (typeof value !== "object" || value === null) {
    throw new AwakenApiError(status, { detail: "malformed session retention response" });
  }
  const obj = value as Record<string, unknown>;
  if (
    obj["object"] !== "awaken.session_retention" ||
    typeof obj["session_id"] !== "string" ||
    typeof obj["inherited_environment_idle_mode"] !== "string"
  ) {
    throw new AwakenApiError(status, { detail: "incomplete session retention payload" });
  }
  return value as SessionRetentionView;
}

const DEFAULT_SERVER_TIMEOUT_MS = 30_000;
const MAX_SERVER_RESPONSE_BYTES = 16 * 1024 * 1024;

async function readBoundedResponseText(
  response: Response,
  maxBytes: number = MAX_SERVER_RESPONSE_BYTES,
): Promise<string> {
  const declaredLength = response.headers.get("content-length");
  if (declaredLength !== null) {
    const parsedLength = Number(declaredLength);
    if (Number.isFinite(parsedLength) && parsedLength > maxBytes) {
      await response.body?.cancel().catch(() => {});
      throw new AwakenApiError(response.status, {
        detail: `upstream response exceeded ${maxBytes} byte limit`,
      });
    }
  }
  if (!response.body) {
    const text = await response.text();
    if (new TextEncoder().encode(text).byteLength > maxBytes) {
      throw new AwakenApiError(response.status, {
        detail: `upstream response exceeded ${maxBytes} byte limit`,
      });
    }
    return text;
  }
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value) continue;
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel().catch(() => {});
        throw new AwakenApiError(response.status, {
          detail: `upstream response exceeded ${maxBytes} byte limit`,
        });
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }
  const merged = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    merged.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return new TextDecoder().decode(merged);
}

async function readProblem(response: Response): Promise<ProblemDetails> {
  try {
    const text = await readBoundedResponseText(response, 1024 * 1024);
    const parsed: unknown = JSON.parse(text);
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
    // Non-JSON or oversized upstream error falls through to status-only details.
  }
  return { status: response.status, title: response.statusText || `HTTP ${response.status}` };
}

async function readJsonResponse(response: Response, label: string): Promise<unknown> {
  const text = await readBoundedResponseText(response);
  try {
    return JSON.parse(text);
  } catch {
    throw new AwakenApiError(response.status, {
      detail: `upstream returned non-JSON ${label} response`,
    });
  }
}

export class AwakenServerClient {
  readonly #baseUrl: string;
  readonly #apiKey: string;
  readonly #workspaceId: string | undefined;
  readonly #fetch: typeof globalThis.fetch;
  readonly #timeoutMs: number;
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
    this.#timeoutMs = options.timeoutMs ?? DEFAULT_SERVER_TIMEOUT_MS;
    this.#runtimeProbe = options.runtimeProbe;
  }

  /**
   * Single authenticated backend transport. Enforces the server-runtime guard,
   * fail-closed redirects (`redirect: "error"`), and never leaks apiKey in errors.
   */
  async #request(
    method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE",
    path: string,
    body?: Record<string, unknown>,
    extraHeaders?: Record<string, string>,
    options?: RequestOptions,
  ): Promise<Response> {
    assertServerRuntime(this.#runtimeProbe);
    const headers = new Headers(extraHeaders);
    headers.set("Authorization", `Bearer ${this.#apiKey}`);
    headers.set("Accept", "application/json");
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

  #composeSignal(caller?: AbortSignal): AbortSignal {
    const timeout = AbortSignal.timeout(this.#timeoutMs);
    return caller ? AbortSignal.any([caller, timeout]) : timeout;
  }

  /**
   * Discover runnable models from `GET /v1/config/catalog` strictly filtered
   * by explicit `offering.status === "active"`.
   */
  async listActiveCatalogModels(
    options?: RequestOptions,
  ): Promise<readonly CatalogModelOffering[]> {
    const response = await this.#request("GET", "/v1/config/catalog", undefined, undefined, options);
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "catalog");
    if (typeof parsed !== "object" || parsed === null) {
      throw new AwakenApiError(response.status, { detail: "malformed catalog response" });
    }
    const offerings = (parsed as Record<string, unknown>)["offerings"];
    if (!Array.isArray(offerings)) {
      return [];
    }
    return offerings.filter(
      (item): item is CatalogModelOffering =>
        typeof item === "object" &&
        item !== null &&
        typeof (item as Record<string, unknown>)["model_id"] === "string" &&
        (item as Record<string, unknown>)["status"] === "active",
    );
  }

  /**
   * Create a Client Session (`POST /v1/awaken/client-sessions`) with optional
   * owner bindings, resources, vault ids, narrowing policy, and initial token.
   */
  async createClientSession(
    input: CreateClientSessionInput,
    options?: RequestOptions,
  ): Promise<ClientSessionView> {
    const body = buildCreateClientSessionBody(input);
    const extraHeaders: Record<string, string> = {};
    if (input.idempotencyKey !== undefined) {
      extraHeaders["Idempotency-Key"] = validateIdempotencyKey(input.idempotencyKey);
    }
    const response = await this.#request(
      "POST",
      "/v1/awaken/client-sessions",
      body,
      extraHeaders,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "client session");
    return parseClientSessionView(response.status, parsed);
  }

  /**
   * Cursor-paginated list of owned Client Sessions (`GET /v1/awaken/client-sessions`).
   * Never returns browser tokens.
   */
  async listClientSessions(
    query: ListClientSessionsQuery = {},
    options?: RequestOptions,
  ): Promise<ListClientSessionsResult> {
    const qs = new URLSearchParams();
    if (query.userId !== undefined) {
      qs.set("user_id", requireNonEmpty(query.userId, "userId"));
    }
    if (query.tenantId !== undefined) {
      qs.set("tenant_id", requireNonEmpty(query.tenantId, "tenantId"));
    }
    if (query.agentId !== undefined) {
      qs.set("agent_id", requireNonEmpty(query.agentId, "agentId"));
    }
    if (query.includeArchived !== undefined) {
      qs.set("include_archived", String(Boolean(query.includeArchived)));
    }
    if (query.limit !== undefined) {
      if (!Number.isInteger(query.limit) || query.limit <= 0 || query.limit > 200) {
        throw new AwakenValidationError("limit must be an integer between 1 and 200");
      }
      qs.set("limit", String(query.limit));
    }
    if (query.cursor !== undefined) {
      qs.set("cursor", requireNonEmpty(query.cursor, "cursor"));
    }
    const suffix = qs.toString() ? `?${qs.toString()}` : "";
    const response = await this.#request(
      "GET",
      `/v1/awaken/client-sessions${suffix}`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "client session list");
    if (typeof parsed !== "object" || parsed === null) {
      throw new AwakenApiError(response.status, { detail: "malformed client session list response" });
    }
    const obj = parsed as Record<string, unknown>;
    if (!Array.isArray(obj["data"])) {
      throw new AwakenApiError(response.status, { detail: "incomplete client session list payload" });
    }
    const data = obj["data"].map((item) => {
      const view = parseClientSessionView(response.status, item);
      const { client_token: _omitted, ...safe } = view;
      return safe as ClientSessionView;
    });
    return {
      object: "list",
      data,
      next_cursor: typeof obj["next_cursor"] === "string" ? obj["next_cursor"] : null,
      has_more: Boolean(obj["has_more"]),
    };
  }

  /**
   * Fetch one Client Session in O(1) (`GET /v1/awaken/client-sessions/{id}`).
   */
  async getClientSession(
    sessionId: string,
    options?: RequestOptions,
  ): Promise<ClientSessionView> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const response = await this.#request(
      "GET",
      `/v1/awaken/client-sessions/${encodeURIComponent(id)}`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "client session");
    const view = parseClientSessionView(response.status, parsed);
    const { client_token: _omitted, ...safe } = view;
    return safe as ClientSessionView;
  }

  /**
   * Patch `title` and/or `metadata` keys (`PATCH /v1/awaken/client-sessions/{id}`).
   */
  async updateClientSession(
    sessionId: string,
    patch: UpdateClientSessionInput,
    options?: RequestOptions,
  ): Promise<ClientSessionView> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const body: Record<string, unknown> = {};
    if (patch.title !== undefined) body["title"] = patch.title;
    if (patch.metadata !== undefined) body["metadata"] = patch.metadata;
    const extraHeaders: Record<string, string> = {};
    if (patch.idempotencyKey !== undefined) {
      extraHeaders["Idempotency-Key"] = validateIdempotencyKey(patch.idempotencyKey);
    }
    const response = await this.#request(
      "PATCH",
      `/v1/awaken/client-sessions/${encodeURIComponent(id)}`,
      body,
      extraHeaders,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "client session");
    return parseClientSessionView(response.status, parsed);
  }

  /**
   * Archive a Client Session (`DELETE /v1/awaken/client-sessions/{id}`).
   */
  async archiveClientSession(
    sessionId: string,
    options?: RequestOptions,
  ): Promise<void> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const response = await this.#request(
      "DELETE",
      `/v1/awaken/client-sessions/${encodeURIComponent(id)}`,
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

  /**
   * Mint or renew a short-lived browser token (`POST /v1/awaken/client-sessions/{id}/tokens`).
   */
  /**
   * Read Awaken-native Agent extensions (`GET /v1/awaken/agents/{id}/extensions[?version=N]`).
   */
  async getAgentExtensions(
    agentId: string,
    options?: GetAgentVersionOptions,
  ): Promise<AgentExtensionsView> {
    const id = requireNonEmpty(agentId, "agentId");
    if (options?.version !== undefined && (!Number.isInteger(options.version) || options.version <= 0)) {
      throw new AwakenValidationError("version must be a positive integer");
    }
    const query = options?.version !== undefined ? `?version=${options.version}` : "";
    const response = await this.#request(
      "GET",
      `/v1/awaken/agents/${encodeURIComponent(id)}/extensions${query}`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "agent extensions");
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      typeof (parsed as Record<string, unknown>)["agent_id"] !== "string"
    ) {
      throw new AwakenApiError(response.status, {
        detail: "malformed agent extensions response",
      });
    }
    return parsed as AgentExtensionsView;
  }

  /**
   * Read the unified declarative Agent spec (`GET /v1/awaken/agents/{id}/spec[?version=N]`).
   */
  async getAgentSpec(
    agentId: string,
    options?: GetAgentVersionOptions,
  ): Promise<AgentSpecView> {
    const id = requireNonEmpty(agentId, "agentId");
    if (options?.version !== undefined && (!Number.isInteger(options.version) || options.version <= 0)) {
      throw new AwakenValidationError("version must be a positive integer");
    }
    const query = options?.version !== undefined ? `?version=${options.version}` : "";
    const response = await this.#request(
      "GET",
      `/v1/awaken/agents/${encodeURIComponent(id)}/spec${query}`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "agent spec");
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      typeof (parsed as Record<string, unknown>)["agent_id"] !== "string"
    ) {
      throw new AwakenApiError(response.status, {
        detail: "malformed agent spec response",
      });
    }
    return parsed as AgentSpecView;
  }

  /**
   * Atomically push a declarative Core + Awaken Overlay Agent spec
   * (`PUT /v1/awaken/agents/{id}/spec`): single version bump, idempotent no-op
   * when unchanged, and stateless `dry_run: true` validation/diff.
   */
  async putAgentSpec(
    agentId: string,
    input: PutAgentSpecInput,
    options?: RequestOptions,
  ): Promise<AgentSpecView> {
    const id = requireNonEmpty(agentId, "agentId");
    if (
      input.expected_version !== undefined &&
      (!Number.isInteger(input.expected_version) || input.expected_version < 0)
    ) {
      throw new AwakenValidationError("expected_version must be a non-negative integer");
    }
    const response = await this.#request(
      "PUT",
      `/v1/awaken/agents/${encodeURIComponent(id)}/spec`,
      { ...input },
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "agent spec");
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      typeof (parsed as Record<string, unknown>)["agent_id"] !== "string"
    ) {
      throw new AwakenApiError(response.status, {
        detail: "malformed agent spec response",
      });
    }
    return parsed as AgentSpecView;
  }

  /**
   * Incrementally patch Awaken-native Agent extensions without repeating Anthropic
   * core fields (`PATCH /v1/awaken/agents/{id}/extensions`, pre-validates and
   * publishes atomically by default).
   */
  async patchAgentExtensions(
    agentId: string,
    patch: PatchAgentExtensionsInput,
    options?: RequestOptions,
  ): Promise<AgentExtensionsView> {
    const id = requireNonEmpty(agentId, "agentId");
    if (patch.version !== undefined && (!Number.isInteger(patch.version) || patch.version <= 0)) {
      throw new AwakenValidationError("version must be a positive integer");
    }
    const response = await this.#request(
      "PATCH",
      `/v1/awaken/agents/${encodeURIComponent(id)}/extensions`,
      { ...patch },
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "agent extensions");
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      typeof (parsed as Record<string, unknown>)["agent_id"] !== "string"
    ) {
      throw new AwakenApiError(response.status, {
        detail: "malformed agent extensions response",
      });
    }
    return parsed as AgentExtensionsView;
  }

  /**
   * Mint or renew a short-lived (`<= 900s`, default `300s`) browser capability
   * token (`aat_*`) for an existing Managed Session (`POST /v1/awaken/sessions/{id}/tokens`).
   * Strictly blind to application `user`/`owner`/`tenant`: authenticate and
   * authorize end-users in your own backend before calling this method.
   */
  async mintSessionToken(
    sessionId: string,
    input: MintClientSessionTokenInput = {},
    options?: RequestOptions,
  ): Promise<IssuedClientToken> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const body = buildClientAccessPayload(input);
    if (input.externalThreadId !== undefined) {
      body["external_thread_id"] = requireNonEmpty(
        input.externalThreadId,
        "externalThreadId",
      );
    }
    const response = await this.#request(
      "POST",
      `/v1/awaken/sessions/${encodeURIComponent(id)}/tokens`,
      body,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "client token");
    return parseIssuedClientToken(response.status, parsed);
  }

  /**
   * Revoke a browser capability token bound to a Managed Session
   * (`DELETE /v1/awaken/sessions/{sessionId}/tokens/{tokenId}`).
   */
  async revokeSessionToken(
    sessionId: string,
    tokenId: string,
    options?: RequestOptions,
  ): Promise<void> {
    const sid = requireNonEmpty(sessionId, "sessionId");
    const tid = requireNonEmpty(tokenId, "tokenId");
    const response = await this.#request(
      "DELETE",
      `/v1/awaken/sessions/${encodeURIComponent(sid)}/tokens/${encodeURIComponent(tid)}`,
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

  /**
   * Explicitly suspend idle Sandbox compute for a Managed Session while keeping
   * it resumable (`POST /v1/awaken/sessions/{id}/suspend`).
   */
  async suspendSession(
    sessionId: string,
    options?: RequestOptions,
  ): Promise<SessionSandboxSuspendResult> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const response = await this.#request(
      "POST",
      `/v1/awaken/sessions/${encodeURIComponent(id)}/suspend`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "sandbox suspend");
    return parseSuspendResponse(response.status, parsed);
  }

  /**
   * Read per-Session retention overrides and effective inherited Environment
   * idle defaults (`GET /v1/awaken/sessions/{id}/retention`).
   */
  async getSessionRetention(
    sessionId: string,
    options?: RequestOptions,
  ): Promise<SessionRetentionView> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const response = await this.#request(
      "GET",
      `/v1/awaken/sessions/${encodeURIComponent(id)}/retention`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "session retention");
    return parseSessionRetentionResponse(response.status, parsed);
  }

  /**
   * Configure or clear per-Session retention overrides
   * (`PATCH /v1/awaken/sessions/{id}/retention`).
   */
  async patchSessionRetention(
    sessionId: string,
    input: PatchSessionRetentionInput,
    options?: RequestOptions,
  ): Promise<SessionRetentionView> {
    const id = requireNonEmpty(sessionId, "sessionId");
    if (typeof input !== "object" || input === null) {
      throw new AwakenValidationError("retention patch input must be an object");
    }
    validateOptionalRetentionSecs(
      "idle_suspend_after_secs",
      input.idle_suspend_after_secs,
    );
    validateOptionalRetentionSecs(
      "idle_archive_after_secs",
      input.idle_archive_after_secs,
    );
    validateOptionalRetentionSecs(
      "archived_delete_after_secs",
      input.archived_delete_after_secs,
    );
    if (
      typeof input.idle_suspend_after_secs === "number" &&
      typeof input.idle_archive_after_secs === "number" &&
      input.idle_suspend_after_secs >= input.idle_archive_after_secs
    ) {
      throw new AwakenValidationError(
        "idle_suspend_after_secs must be strictly less than idle_archive_after_secs",
      );
    }
    const body: Record<string, number | null> = {};
    if ("idle_suspend_after_secs" in input && input.idle_suspend_after_secs !== undefined) {
      body["idle_suspend_after_secs"] = input.idle_suspend_after_secs;
    }
    if ("idle_archive_after_secs" in input && input.idle_archive_after_secs !== undefined) {
      body["idle_archive_after_secs"] = input.idle_archive_after_secs;
    }
    if (
      "archived_delete_after_secs" in input &&
      input.archived_delete_after_secs !== undefined
    ) {
      body["archived_delete_after_secs"] = input.archived_delete_after_secs;
    }
    const response = await this.#request(
      "PATCH",
      `/v1/awaken/sessions/${encodeURIComponent(id)}/retention`,
      body,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "session retention");
    return parseSessionRetentionResponse(response.status, parsed);
  }

  /**
   * Read per-Session permission narrowing overrides and guardrail checks
   * (`GET /v1/awaken/sessions/{id}/permission`).
   */
  async getSessionPermission(
    sessionId: string,
    options?: RequestOptions,
  ): Promise<SessionPermissionView> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const response = await this.#request(
      "GET",
      `/v1/awaken/sessions/${encodeURIComponent(id)}/permission`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "session permission");
    return parseSessionPermissionResponse(response.status, parsed);
  }

  /**
   * Configure per-Session permission overrides and guardrail checks within the
   * Workspace safety ceiling (`PATCH /v1/awaken/sessions/{id}/permission`).
   */
  async patchSessionPermission(
    sessionId: string,
    input: PatchSessionPermissionInput,
    options?: RequestOptions,
  ): Promise<SessionPermissionView> {
    const id = requireNonEmpty(sessionId, "sessionId");
    if (typeof input !== "object" || input === null) {
      throw new AwakenValidationError("permission patch input must be an object");
    }
    const body = buildSessionPermissionBody(input);
    const response = await this.#request(
      "PATCH",
      `/v1/awaken/sessions/${encodeURIComponent(id)}/permission`,
      body,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "session permission");
    return parseSessionPermissionResponse(response.status, parsed);
  }

  /**
   * @deprecated Prefer `mintSessionToken(sessionId, input, options)` targeting
   * `POST /v1/awaken/sessions/{id}/tokens`.
   */
  async mintClientSessionToken(
    sessionId: string,
    input: MintClientSessionTokenInput = {},
    options?: RequestOptions,
  ): Promise<IssuedClientToken> {
    return this.mintSessionToken(sessionId, input, options);
  }

  /**
   * @deprecated Prefer `revokeSessionToken(sessionId, tokenId, options)` targeting
   * `DELETE /v1/awaken/sessions/{sessionId}/tokens/{tokenId}`.
   */
  async revokeClientSessionToken(
    sessionId: string,
    tokenId: string,
    options?: RequestOptions,
  ): Promise<void> {
    return this.revokeSessionToken(sessionId, tokenId, options);
  }

  /**
   * Submit an explicit `user.tool_confirmation` decision
   * (`POST /v1/awaken/client-sessions/{id}/confirm`).
   */
  async confirmClientSessionTool(
    sessionId: string,
    input: ConfirmClientSessionToolInput,
    options?: RequestOptions,
  ): Promise<void> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const toolUseId = requireNonEmpty(input.toolUseId, "toolUseId");
    if (input.result !== "allow" && input.result !== "deny") {
      throw new AwakenValidationError('result must be "allow" or "deny"');
    }
    const body: Record<string, unknown> = {
      tool_use_id: toolUseId,
      result: input.result,
      ...(input.denyMessage === undefined ? {} : { deny_message: input.denyMessage }),
    };
    const response = await this.#request(
      "POST",
      `/v1/awaken/client-sessions/${encodeURIComponent(id)}/confirm`,
      body,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    if (response.body) {
      await response.body.cancel().catch(() => undefined);
    }
  }

  /**
   * @deprecated Prefer `suspendSession(sessionId, options)` targeting
   * `POST /v1/awaken/sessions/{id}/suspend`.
   */
  async suspendClientSession(
    sessionId: string,
    options?: RequestOptions,
  ): Promise<SessionSandboxSuspendResult> {
    return this.suspendSession(sessionId, options);
  }

  /**
   * Read a bounded diagnostic trace window for a Client Session
   * (`GET /v1/awaken/client-sessions/{id}/trace`).
   * For complete historical traversal, paginate `GET /v1/sessions/{id}/events`
   * via the official Anthropic SDK (`beta.sessions.events.list`).
   */
  async getClientSessionTrace(
    sessionId: string,
    query: GetClientSessionTraceQuery = {},
    options?: RequestOptions,
  ): Promise<ClientSessionTrace> {
    const id = requireNonEmpty(sessionId, "sessionId");
    const qs = new URLSearchParams();
    if (query.limit !== undefined) {
      if (!Number.isInteger(query.limit) || query.limit <= 0 || query.limit > 500) {
        throw new AwakenValidationError("limit must be an integer between 1 and 500");
      }
      qs.set("limit", String(query.limit));
    }
    const suffix = qs.toString() ? `?${qs.toString()}` : "";
    const response = await this.#request(
      "GET",
      `/v1/awaken/client-sessions/${encodeURIComponent(id)}/trace${suffix}`,
      undefined,
      undefined,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "client session trace");
    if (typeof parsed !== "object" || parsed === null) {
      throw new AwakenApiError(response.status, { detail: "malformed client session trace response" });
    }
    const obj = parsed as Record<string, unknown>;
    if (typeof obj["session_id"] !== "string" || !Array.isArray(obj["events"])) {
      throw new AwakenApiError(response.status, { detail: "incomplete client session trace payload" });
    }
    return {
      session_id: obj["session_id"],
      status: typeof obj["status"] === "string" ? obj["status"] : "unknown",
      event_count:
        typeof obj["event_count"] === "number" ? obj["event_count"] : obj["events"].length,
      truncated: Boolean(obj["truncated"]),
      next_page: typeof obj["next_page"] === "string" ? obj["next_page"] : null,
      usage:
        typeof obj["usage"] === "object" && obj["usage"] !== null
          ? (obj["usage"] as Readonly<Record<string, unknown>>)
          : {},
      tool_calls: Array.isArray(obj["tool_calls"])
        ? (obj["tool_calls"] as readonly ClientSessionTraceToolCall[])
        : [],
      events: obj["events"] as readonly Readonly<Record<string, unknown>>[],
    };
  }

  /**
   * Issue a short-lived browser client token:
   * - Existing session (`sessionId`): mints via canonical `POST /v1/awaken/sessions/{id}/tokens`.
   * - New session (`createSession`): uses canonical two-step `POST /v1/sessions` +
   *   `POST /v1/awaken/sessions/{id}/tokens` by default (zero deprecation headers).
   *   Falls back to the legacy `/v1/awaken/client-sessions` endpoint only when
   *   deprecated `owner` or `policy` fields are explicitly supplied.
   */
  async issueClientToken(
    input: IssueClientTokenInput,
    options?: RequestOptions,
  ): Promise<IssuedClientToken> {
    const externalThreadId = requireNonEmpty(input.externalThreadId, "externalThreadId");
    const hasSessionId = input.sessionId !== undefined;
    const hasCreateSession = input.createSession !== undefined;
    if (hasSessionId === hasCreateSession) {
      throw new AwakenValidationError(
        "specify exactly one of sessionId or createSession",
      );
    }

    const clientAccess: ClientSessionAccessInput = {
      ...(input.protocols === undefined ? {} : { protocols: input.protocols }),
      ...(input.operations === undefined ? {} : { operations: input.operations }),
      ...(input.expiresInSeconds === undefined ? {} : { expiresInSeconds: input.expiresInSeconds }),
      ...(input.allowedOrigin === undefined ? {} : { allowedOrigin: input.allowedOrigin }),
    };

    if (hasSessionId) {
      const sid = requireNonEmpty(input.sessionId!, "sessionId");
      if (input.idempotencyKey !== undefined) {
        validateIdempotencyKey(input.idempotencyKey);
      }
      return this.mintSessionToken(
        sid,
        {
          externalThreadId,
          ...clientAccess,
        },
        options,
      );
    }

    const cs = input.createSession!;
    const mergedAccess: ClientSessionAccessInput = {
      ...cs.clientAccess,
      ...clientAccess,
    };
    const idemKey = input.idempotencyKey ?? cs.idempotencyKey;
    const extraHeaders: Record<string, string> = {};
    if (idemKey !== undefined) {
      extraHeaders["Idempotency-Key"] = validateIdempotencyKey(idemKey);
    }

    // Canonical user-blind path: POST /v1/sessions -> POST /v1/awaken/sessions/{id}/tokens.
    // Only fall back to retired /v1/awaken/client-sessions when deprecated owner/policy is set.
    if (cs.owner === undefined && cs.policy === undefined) {
      buildClientAccessPayload(mergedAccess);
      const agent = normalizeAgentRef(cs.agent, "createSession.agent");
      const agentWire =
        typeof agent === "string"
          ? agent
          : {
              id: agent.id,
              type: "agent",
              ...(agent.version === undefined ? {} : { version: agent.version }),
            };
      const sessionBody: Record<string, unknown> = {
        agent: agentWire,
        environment_id:
          cs.environmentId !== undefined
            ? requireNonEmpty(cs.environmentId, "createSession.environmentId")
            : "env_default",
      };
      if (cs.title !== undefined) sessionBody["title"] = cs.title;
      if (cs.metadata !== undefined) sessionBody["metadata"] = { ...cs.metadata };
      if (cs.resources !== undefined) sessionBody["resources"] = [...cs.resources];
      if (cs.vaultIds !== undefined) sessionBody["vault_ids"] = [...cs.vaultIds];

      const sessionResp = await this.#request(
        "POST",
        "/v1/sessions",
        sessionBody,
        {
          "anthropic-beta": "managed-agents-2026-04-01",
          ...extraHeaders,
        },
        options,
      );
      if (!sessionResp.ok) {
        throw new AwakenApiError(sessionResp.status, await readProblem(sessionResp));
      }
      const sessionParsed = await readJsonResponse(sessionResp, "managed session");
      const createdId =
        typeof sessionParsed === "object" &&
        sessionParsed !== null &&
        typeof (sessionParsed as Record<string, unknown>)["id"] === "string"
          ? ((sessionParsed as Record<string, unknown>)["id"] as string)
          : "";
      if (!createdId) {
        throw new AwakenApiError(sessionResp.status, {
          detail: "malformed managed session response: missing id",
        });
      }
      return this.mintSessionToken(
        createdId,
        {
          externalThreadId,
          ...mergedAccess,
        },
        options,
      );
    }

    const body = buildCreateClientSessionBody(
      {
        ...cs,
        externalThreadId,
        clientAccess: mergedAccess,
      },
      "createSession.agent",
    );
    const response = await this.#request(
      "POST",
      "/v1/awaken/client-sessions",
      body,
      extraHeaders,
      options,
    );
    if (!response.ok) {
      throw new AwakenApiError(response.status, await readProblem(response));
    }
    const parsed = await readJsonResponse(response, "client token");
    if (typeof parsed === "object" && parsed !== null && "client_token" in parsed) {
      return parseIssuedClientToken(
        response.status,
        (parsed as Record<string, unknown>)["client_token"],
      );
    }
    return parseIssuedClientToken(response.status, parsed);
  }

  /**
   * @deprecated Prefer `revokeClientSessionToken(sessionId, tokenId)` which targets
   * `/v1/awaken/client-sessions/{sessionId}/tokens/{tokenId}`.
   */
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
    const parsed = await readJsonResponse(response, "sandbox suspend");
    return parseSuspendResponse(response.status, parsed);
  }
}

export function createAwakenServerClient(
  options: AwakenServerClientOptions,
): AwakenServerClient {
  return new AwakenServerClient(options);
}

const VALID_AUTO_MODES = new Set<AutoEvaluationMode>([
  "observing_only",
  "system_one",
  "llm",
  "hybrid",
  "disabled",
]);
const VALID_ERROR_FALLBACKS = new Set<AutoErrorFallback>(["indeterminate", "deny"]);
const VALID_CHECK_EFFECTS = new Set<PermissionCheckEffect>(["deny", "ask"]);

function buildSessionPermissionBody(
  input: PatchSessionPermissionInput,
): Record<string, unknown> {
  const body: Record<string, unknown> = {};
  if (input.mode !== undefined) {
    if (!VALID_AUTO_MODES.has(input.mode)) {
      throw new AwakenValidationError(`invalid permission mode: ${String(input.mode)}`);
    }
    body["mode"] = input.mode;
  }
  if (input.on_error !== undefined) {
    if (!VALID_ERROR_FALLBACKS.has(input.on_error)) {
      throw new AwakenValidationError(`invalid on_error fallback: ${String(input.on_error)}`);
    }
    body["on_error"] = input.on_error;
  }
  if (input.primary !== undefined) {
    requireNonEmpty(input.primary.model_ref, "primary.model_ref");
    body["primary"] = { ...input.primary };
  }
  if (input.escalation !== undefined) {
    requireNonEmpty(input.escalation.model_ref, "escalation.model_ref");
    body["escalation"] = { ...input.escalation };
  }
  if (input.guidance !== undefined) {
    body["guidance"] = input.guidance;
  }
  if (input.checks !== undefined) {
    if (!Array.isArray(input.checks)) {
      throw new AwakenValidationError("checks must be an array");
    }
    for (const check of input.checks) {
      requireNonEmpty(check.id, "checks[].id");
      if (!VALID_CHECK_EFFECTS.has(check.effect)) {
        throw new AwakenValidationError(
          `check \`${check.id}\` effect must be "deny" or "ask"`,
        );
      }
      const hasPrompt = typeof check.prompt === "string" && check.prompt.trim().length > 0;
      const hasMatchArgs = Array.isArray(check.match_args) && check.match_args.length > 0;
      if (!hasPrompt && !hasMatchArgs) {
        throw new AwakenValidationError(
          `check \`${check.id}\` must specify a non-empty prompt or match_args`,
        );
      }
    }
    body["checks"] = input.checks.map((c) => ({ ...c }));
  }
  return body;
}

function parseSessionPermissionResponse(
  status: number,
  parsed: unknown,
): SessionPermissionView {
  if (typeof parsed !== "object" || parsed === null) {
    throw new AwakenApiError(status, { detail: "malformed session permission response" });
  }
  const obj = parsed as Record<string, unknown>;
  if (
    typeof obj["session_id"] !== "string" ||
    typeof obj["revision"] !== "number" ||
    !Array.isArray(obj["checks"])
  ) {
    throw new AwakenApiError(status, { detail: "incomplete session permission payload" });
  }
  return {
    object: "awaken.session_permission",
    session_id: obj["session_id"],
    revision: obj["revision"],
    ...(obj["mode"] !== undefined ? { mode: obj["mode"] as AutoEvaluationMode } : {}),
    ...(obj["on_error"] !== undefined ? { on_error: obj["on_error"] as AutoErrorFallback } : {}),
    ...(obj["primary"] !== undefined ? { primary: obj["primary"] as EvaluatorBackendConfig } : {}),
    ...(obj["escalation"] !== undefined
      ? { escalation: obj["escalation"] as EvaluatorBackendConfig }
      : {}),
    ...(typeof obj["guidance"] === "string" ? { guidance: obj["guidance"] } : {}),
    checks: obj["checks"] as readonly PermissionCheckRuleInput[],
  };
}
