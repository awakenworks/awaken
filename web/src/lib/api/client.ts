// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: The sole fetch/storage/Workspace routing seam is security-significant browser code and
// @formal reason: not currently Rust/Kani-proved.
import { EventSource as FetchEventSource } from "eventsource";
// The ONLY module that touches fetch (enforced by web/scripts/lint.mjs).
// Injects the IAM bearer, and maps both error dialects the host speaks:
// RFC 9457 problem+json (admin plane) and the managed error envelope
// { type: "error", error: { type, message } } (sessions/vaults).

import type { AgentConfigItem, AgentInputConfig, CreateSessionRequest, CursorPage, FileArtifact, FileListResponse, ManagedModelPage, MemoryEntry, MemoryStore, Page, Session, Skill } from "./types";

const CLOUD_SESSION_TOKEN_KEY = "awaken.product.session-bearer";
export const AUTHENTICATION_REQUIRED_EVENT = "awaken:authentication-required";

export const API_BETAS = {
  managed: "managed-agents-2026-04-01",
  memory: "agent-memory-2026-07-22",
  skills: "skills-2025-10-02",
  dreaming: "dreaming-2026-04-21",
  files: "files-api-2025-04-14",
} as const;

/**
 * Select the exact protocol opt-in for one API family. Memory and Skills are
 * intentionally exclusive families: the server rejects a Managed beta on
 * Memory routes, so this must be path-aware rather than a global default.
 */
export function betaForPath(path: string): string | undefined {
  const pathname = path.split(/[?#]/, 1)[0];
  const family = pathname.match(/^\/v1\/(?:workspaces\/[^/]+\/)?([^/]+)/)?.[1];
  if (family === "memory_stores") return API_BETAS.memory;
  if (family === "skills") return API_BETAS.skills;
  if (family === "files") return API_BETAS.files;
  if (family === "dreams") {
    return `${API_BETAS.managed},${API_BETAS.dreaming}`;
  }
  if (["sessions", "agents", "environments", "deployments", "deployment_runs", "vaults"].includes(family ?? "")) {
    return API_BETAS.managed;
  }
  return undefined;
}

function requestHeaders(path: string, extra?: Record<string, string>): Record<string, string> {
  const headers: Record<string, string> = { ...(extra ?? {}) };
  const beta = betaForPath(path);
  if (beta) headers["anthropic-beta"] = beta;
  const token = getToken();
  if (token) headers.authorization = `Bearer ${token}`;
  return headers;
}

export function getToken(): string {
  try {
    return globalThis.sessionStorage?.getItem(CLOUD_SESSION_TOKEN_KEY)
      ?? "";
  } catch {
    return "";
  }
}

export function clearProductSessionBearer(): void {
  try {
    globalThis.sessionStorage?.removeItem(CLOUD_SESSION_TOKEN_KEY);
  } catch {
    // The redirect still fails closed when browser storage is unavailable.
  }
}

/** One browser-wide authentication boundary for every transport. A stale IAM
 * bearer must not leave individual pages rendering unrelated query errors. */
function signalAuthenticationRequired(): void {
  clearProductSessionBearer();
  if (typeof window !== "undefined") {
    window.dispatchEvent(new Event(AUTHENTICATION_REQUIRED_EVENT));
  }
}

// ---- workspace scope seam (ADR-0048 addressing / ADR-0063 ownership) ----
// Hosted routes select a coordinate authorized by the server. No browser storage
// mirrors that coordinate; standalone calls use the server-resolved/default scope.
let resolvedWorkspaceId = "";

export function workspaceFromPath(pathname: string): string {
  const encoded = pathname.match(/^\/w\/([^/]+)/)?.[1];
  if (!encoded) return "";
  try {
    return decodeURIComponent(encoded);
  } catch {
    return "";
  }
}

function routeWorkspace(): string {
  const workspace = workspaceFromPath(globalThis.location?.pathname ?? "");
  return workspace === "default" ? "" : workspace;
}

/** Pure decision seam: the route-selected workspace wins; the authenticated
 * server context resolves the presentation-only `default` label; only a real
 * non-default display id may be used as a final explicit fallback. */
export function workspaceIdForRequest(
  displayWorkspace: string,
  pathWorkspace: string,
  resolvedWorkspace: string,
): string | undefined {
  return pathWorkspace || resolvedWorkspace || (displayWorkspace && displayWorkspace !== "default" ? displayWorkspace : undefined);
}

export function setResolvedWorkspace(workspace: string): void {
  resolvedWorkspaceId = workspace;
}

export function requestWorkspaceId(displayWorkspace: string): string | undefined {
  return workspaceIdForRequest(displayWorkspace, routeWorkspace(), resolvedWorkspaceId);
}

export function workspaceQuery(path: string, displayWorkspace: string): string {
  const workspace = requestWorkspaceId(displayWorkspace);
  if (!workspace) return path;
  return `${path}${path.includes("?") ? "&" : "?"}workspace_id=${encodeURIComponent(workspace)}`;
}

export function workspaceFields(displayWorkspace: string): { workspace_id?: string } {
  const workspace_id = requestWorkspaceId(displayWorkspace);
  return workspace_id ? { workspace_id } : {};
}
/** Scope a flat `/v1/...` path to the route or authenticated server context.
 * No trusted coordinate means standalone default scope; localStorage never
 * selects the authorization target. */
export function ws(path: string): string {
  const w = routeWorkspace() || resolvedWorkspaceId;
  if (!w) return path;
  return path.replace(/^\/v1\//, `/v1/workspaces/${encodeURIComponent(w)}/`);
}

/** One exact configuration read/cache identity for editor, review and authored
 * result cards. Freeze the resolved request path before an asynchronous read. */
export function agentConfigQuery(workspace: string, agentId: string) {
  const path = ws(`/v1/config/agents/${encodeURIComponent(agentId)}`);
  return {
    queryKey: ["config-agent", workspace, agentId] as const,
    queryFn: () => api.get<AgentConfigItem>(path),
    retry: (attempt: number, error: unknown) => !isAbsent(error) && attempt < 2,
  };
}

/** Resource bindings share the same route-owned Workspace fence as config. */
export function agentResourcesQuery(workspace: string, agentId: string) {
  const path = ws(`/v1/config/agents/${encodeURIComponent(agentId)}/resources`);
  return {
    queryKey: ["agent-resources", workspace, agentId] as const,
    queryFn: () => api.get<AgentInputConfig>(path),
    retry: (attempt: number, error: unknown) => !isAbsent(error) && attempt < 2,
  };
}

/** One complete Memory directory/cache coordinate per authorized Workspace. */
export function memoryStoresQuery() {
  const path = ws("/v1/memory_stores");
  return {
    queryKey: ["memory-stores", path] as const,
    queryFn: async ({ signal }: { signal?: AbortSignal } = {}): Promise<Page<MemoryStore>> => ({
      data: await api.getAll<MemoryStore>(path, signal), has_more: false, next_page: null,
    }),
    retry: false as const,
  };
}

/** The existing Managed model directory shared by Dream forms. */
export function managedModelsQuery() {
  const path = ws("/v1/models");
  return { path, queryKey: ["managed-models", path] as const, queryFn: () => api.get<ManagedModelPage>(path) };
}

/** One complete content read for the Memory editor and Dream comparison.
 * Scope and paging belong to the existing API seam, never resource-id-only
 * caches or a second truncated comparison inventory. */
export function memoryEntriesQuery(storeId: string) {
  const path = ws(`/v1/memory_stores/${encodeURIComponent(storeId)}/memories?view=full&limit=100`);
  return { path, queryKey: ["memory-store-entries", path] as const,
    queryFn: async ({ signal }: { signal?: AbortSignal } = {}): Promise<Page<MemoryEntry>> => ({
      data: await api.getAll<MemoryEntry>(path, signal), has_more: false, next_page: null,
    }), retry: false as const };
}

/** One complete Skill directory and frozen request coordinate for the catalog
 * and Agent binding picker. The path, including the resolved Workspace, owns
 * cache identity; a later route cannot retarget this pending read. */
export function skillsQuery() {
  const path = ws("/v1/skills");
  return {
    path,
    queryKey: ["skills", path] as const,
    queryFn: async ({ signal }: { signal?: AbortSignal } = {}): Promise<Page<Skill>> => ({
      data: await api.getAll<Skill>(path, signal), has_more: false, next_page: null,
    }),
    retry: false as const,
  };
}

export class ApiClientError extends Error {
  status: number;
  code: string;
  requestId?: string;
  /** Original Environment commit facts. Revision stays decimal text (u64). */
  environmentCommit?: { id: string; revision?: string };
  constructor(status: number, code: string, message: string, requestId?: string) {
    super(message);
    this.status = status;
    this.code = code;
    this.requestId = requestId;
  }
}

/** A 404/405 from a face that is not mounted — used for capability gating. */
export function isAbsent(err: unknown): boolean {
  return err instanceof ApiClientError && (err.status === 404 || err.status === 405);
}

async function toError(res: Response): Promise<ApiClientError> {
  let code = `http_${res.status}`;
  let message = res.statusText || `HTTP ${res.status}`;
  let requestId = res.headers.get("x-request-id")
    ?? res.headers.get("x-correlation-id")
    ?? undefined;
  try {
    const body: unknown = await res.json();
    if (typeof body === "object" && body !== null) {
      const b = body as Record<string, unknown>;
      if (typeof b.code === "string") {
        // RFC 9457 problem details.
        code = b.code;
        message = [b.title, b.detail].filter((x) => typeof x === "string").join(": ") || message;
        if (typeof b.request_id === "string") requestId = b.request_id;
      } else if (typeof b.error === "object" && b.error !== null) {
        // Managed error envelope and config-extension error bodies both carry
        // the same typed `error` member; some config routes intentionally omit
        // the redundant top-level `type: "error"` wrapper.
        const e = b.error as Record<string, unknown>;
        if (typeof e.type === "string") code = e.type;
        if (typeof e.message === "string") message = e.message;
      }
    }
  } catch {
    /* non-JSON error body — keep the HTTP defaults */
  }
  const error = new ApiClientError(res.status, code, message, requestId);
  const environmentId = res.headers.get("x-awaken-environment-id");
  if (res.headers.get("x-awaken-command-status") === "committed" && environmentId?.trim()) {
    const revision = res.headers.get("x-awaken-environment-revision");
    error.environmentCommit = {
      id: environmentId,
      ...(revision && /^[1-9]\d*$/.test(revision) ? { revision } : {}),
    };
  }
  if (error.status === 401) signalAuthenticationRequired();
  return error;
}

async function request<T>(method: string, path: string, body?: unknown, extraHeaders?: Record<string, string>, signal?: AbortSignal): Promise<T> {
  const headers = requestHeaders(path, extraHeaders);
  if (body !== undefined) headers["content-type"] = "application/json";
  const res = await fetch(path, {
    method,
    headers,
    credentials: "same-origin",
    signal,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (!res.ok) throw await toError(res);
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

/** Multipart upload (the Files API is the one endpoint that takes bytes, not JSON).
 * FormData sets its own multipart content-type + boundary, so we must NOT set it. */
async function upload<T>(path: string, file: File, fields?: Record<string, string>, extraHeaders?: Record<string, string>): Promise<T> {
  const headers = requestHeaders(path, extraHeaders);
  const form = new FormData();
  form.append("file", file);
  for (const [k, v] of Object.entries(fields ?? {})) form.append(k, v);
  const res = await fetch(path, { method: "POST", headers, body: form, credentials: "same-origin" });
  if (!res.ok) throw await toError(res);
  return (await res.json()) as T;
}

export interface MultipartFile {
  readonly path: string;
  readonly blob: Blob;
}

/** Upload a complete path-preserving bundle. Skill directory import and the
 * browser editor both use this exact seam, so neither invents a second wire
 * representation for authored content. */
async function uploadMany<T>(
  path: string,
  files: readonly MultipartFile[],
  fields?: Record<string, string>,
  headers?: Record<string, string>,
): Promise<T> {
  const resolvedHeaders = requestHeaders(path, headers);
  const form = new FormData();
  for (const file of files) form.append("files", file.blob, file.path);
  for (const [key, value] of Object.entries(fields ?? {})) form.append(key, value);
  const response = await fetch(path, {
    method: "POST",
    headers: resolvedHeaders,
    body: form,
    credentials: "same-origin",
  });
  if (!response.ok) throw await toError(response);
  return (await response.json()) as T;
}

async function bytes(path: string): Promise<ArrayBuffer> {
  const headers = requestHeaders(path);
  const response = await fetch(path, { headers, credentials: "same-origin" });
  if (!response.ok) throw await toError(response);
  return response.arrayBuffer();
}

/** Download a file's bytes and save them under `filename`. The content endpoint carries
 * the bearer like any GET, so it goes through the auth path — not a bare `<a href>` that
 * would omit the token. Symmetric with `upload`. */
async function download(path: string, filename: string): Promise<void> {
  const headers = requestHeaders(path);
  const res = await fetch(path, { headers, credentials: "same-origin" });
  if (!res.ok) throw await toError(res);
  const blob = await res.blob();
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}

/** Read one cursor collection through the ordinary auth/Workspace transport.
 * Publish no partial result: a failed/cyclic continuation is not complete
 * history. The caller retains ownership of identity reconciliation and cache. */
async function getAll<T>(path: string, signal?: AbortSignal): Promise<T[]> {
  const separator = path.indexOf("?");
  const pathname = separator < 0 ? path : path.slice(0, separator);
  const query = separator < 0 ? "" : path.slice(separator + 1);
  const parameters = new URLSearchParams(query);
  const visited = new Set<string>();
  const initial = parameters.get("page");
  if (initial) visited.add(initial);
  const rows: T[] = [];
  let nextPath = path;
  for (;;) {
    signal?.throwIfAborted();
    const page = await request<CursorPage<T>>("GET", nextPath, undefined, undefined, signal);
    signal?.throwIfAborted();
    rows.push(...page.data);
    if (page.next_page == null) return rows;
    if (!page.next_page.trim() || visited.has(page.next_page)) {
      throw new ApiClientError(502, "invalid_pagination_cursor", "The history could not be loaded completely. Try again.");
    }
    visited.add(page.next_page);
    parameters.set("page", page.next_page);
    nextPath = `${pathname}?${parameters}`;
  }
}

/** One immutable File metadata observation across chips, history and previews. */
export function fileMetadataQuery(collection: string, id: string) {
  const path = `${collection}/${encodeURIComponent(id)}`;
  return { queryKey: ["file", path], queryFn: () => api.get<FileArtifact>(path), staleTime: 60_000 };
}

/** Files use after_id/has_more, unlike Event page cursors. All File pickers
 * and the catalog share this scoped complete reader and its recovery boundary. */
export function filesQuery(path = ws("/v1/files")) {
  return { queryKey: ["files", path], queryFn: async ({ signal }: { signal?: AbortSignal } = {}) => {
    const rows: FileArtifact[] = [], seen = new Set<string>();
    const [pathname, search] = path.split("?", 2), parameters = new URLSearchParams(search);
    parameters.set("limit", "100");
    let after = "";
    for (;;) {
      if (after) parameters.set("after_id", after);
      const page = await request<FileListResponse>("GET", `${pathname}?${parameters}`, undefined, undefined, signal);
      rows.push(...page.data);
      if (!page.has_more) return rows;
      const cursor = page.last_id;
      if (!cursor || seen.has(cursor)) throw new ApiClientError(502, "invalid_pagination_cursor", "The file list could not be loaded completely. Try again.");
      seen.add(cursor); after = cursor;
    }
  } };
}

export const api = {
  get: <T>(path: string, signal?: AbortSignal) => request<T>("GET", path, undefined, undefined, signal),
  getAll,
  post: <T>(path: string, body?: unknown, headers?: Record<string, string>, signal?: AbortSignal) => request<T>("POST", path, body, headers, signal),
  patch: <T>(path: string, body?: unknown, headers?: Record<string, string>, signal?: AbortSignal) => request<T>("PATCH", path, body, headers, signal),
  put: <T>(path: string, body?: unknown, headers?: Record<string, string>) => request<T>("PUT", path, body, headers),
  del: <T>(path: string, signal?: AbortSignal) => request<T>("DELETE", path, undefined, undefined, signal),
  upload,
  uploadMany,
  bytes,
  download,
};

/**
 * One browser operation's retry identity. An exact payload keeps its key across
 * timeout/retry; editing the payload starts a new operation. The server remains
 * the durable idempotency authority—this class stores no Session receipt.
 */
export class IdempotencyScope {
  private current?: { fingerprint: string; key: string };

  constructor(private readonly prefix: string) {}

  headersFor(payload: unknown): Record<string, string> {
    const fingerprint = JSON.stringify(payload);
    if (!this.current || this.current.fingerprint !== fingerprint) {
      this.current = {
        fingerprint,
        key: `${this.prefix}-${globalThis.crypto.randomUUID()}`,
      };
    }
    return { "idempotency-key": this.current.key };
  }

  /** Close an operation after its success is known. A later identical user
   * intent is a new operation and must not resolve to the old response. */
  complete(): void {
    this.current = undefined;
  }
}

/** The canonical default Cloud Environment identity when no custom default is configured. */
export const DEFAULT_ENVIRONMENT_ID = "env_default";

/**
 * Canonical synchronous Managed Session creation seam. The standard SDK route
 * returns the Session directly; callers cannot opt into a parallel preparation
 * protocol or attach transport-specific headers.
 */
export function createManagedSession(
  request: CreateSessionRequest,
  identity: IdempotencyScope,
): Promise<Session> {
  return api.post<Session>(
    ws("/v1/sessions"),
    request,
    identity.headersFor(request),
  );
}

export interface WorkspacePresentationContext {
  workspace_id: string;
  workspace_display_name?: string;
  organization_id?: string;
  organization_display_name?: string;
  user_display_name?: string;
  /** Trusted current actor coordinate for per-tab presentation, never authorization. */
  principal_scope_key?: string;
}

export async function resolveWorkspaceContext(): Promise<WorkspacePresentationContext> {
  const selected = routeWorkspace();
  const context = await api.get<WorkspacePresentationContext>(ws("/v1/config/workspace-context"));
  if (selected && context.workspace_id !== selected) {
    throw new ApiClientError(
      403,
      "workspace_context_mismatch",
      "The authenticated Workspace does not match this route.",
    );
  }
  setResolvedWorkspace(context.workspace_id);
  return context;
}

export interface ApplicationAccessTokenRequest {
  protocols: Array<"ai-sdk" | "ag-ui">;
  operations: Array<"thread.run" | "thread.messages.read">;
  thread_bindings: Array<{
    external_thread_id: string;
    managed_session_id: string;
  }>;
  expires_in_seconds?: number;
}

export interface IssuedApplicationAccessToken {
  id: string;
  object: "application_access_token";
  token_type: "Bearer";
  access_token: string;
  expires_at: string;
  protocols: Array<"ai-sdk" | "ag-ui">;
  operations: Array<"thread.run" | "thread.messages.read">;
}

/** Browser protocol traffic has narrower authority than the Console. Keep its
 * bearer and cookie policy at the single fetch boundary so a management cookie
 * cannot hide a broken or expired Application Access Token. */
export function applicationProtocolFetch(
  accessToken: string,
  input: RequestInfo | URL,
  init: RequestInit = {},
): Promise<Response> {
  const headers = new Headers(init.headers);
  headers.set("authorization", `Bearer ${accessToken}`);
  return fetch(input, { ...init, headers, credentials: "omit" });
}

/** Exchange the console's management credential for a short-lived application
 * credential. The returned secret stays in the caller's memory; this module does
 * not persist it in localStorage. */
export function issueApplicationAccessToken(
  request: ApplicationAccessTokenRequest,
): Promise<IssuedApplicationAccessToken> {
  return api.post<IssuedApplicationAccessToken>(ws("/v1/application-access-tokens"), request);
}

/** Managed SSE uses the same beta and management identity as ordinary requests.
 * The EventSource implementation owns framing/reconnect/abort. Credentials may
 * only reach this Console origin; redirects cannot create another authority path.
 */
export function openManagedEventSource(path: string): FetchEventSource {
  const url = new URL(path, globalThis.location.origin);
  if (url.origin !== globalThis.location.origin) throw new Error("Managed event streams must use the Console origin");
  return new FetchEventSource(url, {
    fetch: async (input, init) => {
      const headers = new Headers(init?.headers);
      for (const [name, value] of Object.entries(requestHeaders(url.pathname + url.search))) headers.set(name, value);
      const response = await fetch(input, { ...init, headers, credentials: "same-origin", redirect: "error" });
      if (response.status === 401) signalAuthenticationRequired();
      return response;
    },
  });
}
