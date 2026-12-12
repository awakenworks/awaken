import { afterEach, beforeAll, beforeEach, describe, expect, expectTypeOf, it, vi } from "vitest";
import type {
  BetaManagedAgentsSessionResource,
  BetaManagedAgentsSessionResourcesPageCursor,
  BetaManagedAgentsSessionThread,
  BetaManagedAgentsSessionThreadsPageCursor,
  BetaManagedAgentsSessionThreadUsage,
} from "@awaken/managed-sdk-oracle/current-types";
import {
  API_BETAS,
  AUTHENTICATION_REQUIRED_EVENT,
  ApiClientError,
  IdempotencyScope,
  api,
  applicationProtocolFetch,
  betaForPath,
  createManagedSession,
  getToken,
  issueApplicationAccessToken,
  openManagedEventSource,
  setResolvedWorkspace,
  workspaceFromPath,
  workspaceIdForRequest,
  ws,
} from "./client";
import type {
  ListSessionResourcesResponse,
  ListSessionThreadsResponse,
  Session,
  SessionResource,
  SessionThread,
  SessionThreadUsage,
} from "./types";

describe("complete cursor observations", () => {
  afterEach(() => vi.unstubAllGlobals());
  const page = (data: unknown[], next_page: string | null) => new Response(JSON.stringify({ data, next_page }), { headers: { "content-type": "application/json" } });

  it("reads opaque continuations without changing scope, filters, credentials or cancellation", async () => {
    // C1 multi-page collection, C2 opaque cursor, C3 route changes during the
    // read: R1 all pages retain the original path/filter/signal and ordinary
    // beta/auth boundary. Only terminal next_page proves a complete result.
    const signal = new AbortController().signal;
    const fetch = vi.fn()
      .mockImplementationOnce(async () => { vi.stubGlobal("location", { pathname: "/w/team-b/sessions/other" }); return page([1, 2], "opaque /?&"); })
      .mockResolvedValueOnce(page([3], null));
    vi.stubGlobal("fetch", fetch);
    const rows = await api.getAll<number>("/v1/workspaces/team-a/sessions/one/events?limit=2&order=asc", signal);
    expect(rows).toEqual([1, 2, 3]);
    expect(fetch.mock.calls.map(([path]) => path)).toEqual([
      "/v1/workspaces/team-a/sessions/one/events?limit=2&order=asc",
      "/v1/workspaces/team-a/sessions/one/events?limit=2&order=asc&page=opaque+%2F%3F%26",
    ]);
    for (const [, init] of fetch.mock.calls) {
      expect(init.signal).toBe(signal);
      expect(init.credentials).toBe("same-origin");
      expect(init.headers["anthropic-beta"]).toBe(API_BETAS.managed);
    }
  });

  it("does not return partial history when a continuation fails", async () => {
    // R2 first page succeeds + next page fails -> reject the whole observation;
    // React Query retains the previous complete cache rather than a prefix.
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(page([1], "next"))
      .mockResolvedValueOnce(new Response('{"error":{"type":"unavailable","message":"read unavailable"}}', { status: 503 })));
    await expect(api.getAll("/v1/sessions/one/events")).rejects.toMatchObject({ status: 503 });
  });

  it.each(["repeat", ""])("refuses a %s cursor rather than looping or declaring completion", async (cursor) => {
    // R3 repeated/blank continuation -> bounded typed refusal; no dropped
    // history, fabricated completion, or unbounded request loop.
    const fetch = vi.fn().mockImplementation(async () => page([1], cursor));
    vi.stubGlobal("fetch", fetch);
    await expect(api.getAll("/v1/sessions/one/events")).rejects.toMatchObject({ code: "invalid_pagination_cursor" });
    expect(fetch.mock.calls.length).toBe(cursor ? 2 : 1);
  });

  it("cancels between pages before another scoped request", async () => {
    // R4 navigation abort after one page -> no continuation or partial result.
    const controller = new AbortController();
    const fetch = vi.fn().mockImplementation(async () => { controller.abort(); return page([1], "next"); });
    vi.stubGlobal("fetch", fetch);
    await expect(api.getAll("/v1/sessions/one/events", controller.signal)).rejects.toMatchObject({ name: "AbortError" });
    expect(fetch).toHaveBeenCalledOnce();
  });
});

describe("Application Access Token transport", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("omits Console cookies and owns the narrow bearer", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", fetch);
    await applicationProtocolFetch("application-token", "/v1/ag-ui", {
      method: "POST",
      headers: { authorization: "Bearer management-token", "content-type": "application/json" },
      body: "{}",
    });
    const [, init] = fetch.mock.calls[0] as [string, RequestInit];
    const headers = new Headers(init.headers);
    expect(headers.get("authorization")).toBe("Bearer application-token");
    expect(headers.get("content-type")).toBe("application/json");
    expect(init.credentials).toBe("omit");
  });
});

describe("idempotent mutation identity", () => {
  it("reuses an exact payload after timeout and rotates when intent changes", () => {
    // Cause/effect graph: C1 retry payload is exact/changed; C2 no server
    // receipt is available after a transport timeout. Effects: E1 exact retry
    // keeps one key; E2 changed intent gets a new key; E3 known success closes
    // the operation so a later identical user intent gets a new key. The
    // backend remains the receipt/conflict authority.
    // | Rule | Payload/lifecycle | Effect |
    // |---|---|---|
    // | I1 | same, result unknown | same Idempotency-Key |
    // | I2 | changed | new Idempotency-Key |
    // | I3 | same, after complete | new Idempotency-Key |
    const scope = new IdempotencyScope("session-create");
    const first = scope.headersFor({ agent: "a", title: "one" });
    const retry = scope.headersFor({ agent: "a", title: "one" });
    const changed = scope.headersFor({ agent: "a", title: "two" });
    expect(retry).toEqual(first);
    expect(changed["idempotency-key"]).not.toBe(first["idempotency-key"]);
    scope.complete();
    const later = scope.headersFor({ agent: "a", title: "two" });
    expect(later["idempotency-key"]).not.toBe(changed["idempotency-key"]);
  });
});

describe("Managed Session create protocol decision table", () => {
  afterEach(() => vi.unstubAllGlobals());

  /**
   * Cause/effect graph: C1 an official create body and one retry identity enter
   * the canonical client; C2 the standard route is synchronous. Effects: E1
   * POST exactly one SDK-compatible body; E2 add Managed beta/idempotency only;
   * E3 return the Session directly. Rule S1 forbids Prefer and any preparation
   * response shape, eliminating the former parallel async protocol.
   */
  it("uses only the synchronous official create contract", async () => {
    setResolvedWorkspace("");
    vi.stubGlobal("location", { pathname: "/" });
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({
      id: "session-1",
      type: "session",
      status: "idle",
    }), {
      status: 200,
      headers: { "content-type": "application/json" },
    }));
    vi.stubGlobal("fetch", fetch);
    const request = {
      agent: "agent-1",
      environment_id: "env_default",
      initial_events: [{
        type: "user.message" as const,
        content: [{ type: "text" as const, text: "start atomically" }],
      }],
    };

    const created = await createManagedSession(
      request,
      new IdempotencyScope("session-create"),
    );

    expect(created.id).toBe("session-1");
    expect(fetch).toHaveBeenCalledOnce();
    const [path, init] = fetch.mock.calls[0] as [string, RequestInit];
    expect(path).toBe("/v1/sessions");
    expect(init.method).toBe("POST");
    expect(JSON.parse(String(init.body))).toEqual(request);
    expect(init.headers).toMatchObject({
      "anthropic-beta": API_BETAS.managed,
      "content-type": "application/json",
    });
    expect(init.headers).toHaveProperty("idempotency-key");
    expect(init.headers).not.toHaveProperty("Prefer");
    expect(init.headers).not.toHaveProperty("prefer");
    expectTypeOf<"preparation" extends keyof Session ? true : false>()
      .toEqualTypeOf<false>();
  });
});

describe("Managed Session nested wire type authority", () => {
  /**
   * Cause/effect rule T1: when the current SDK changes a Thread agent variant,
   * required lifecycle/usage field, Resource variant, or PageCursor field, the
   * Web aliases change in the same compile. Effects: advisor and full usage are
   * representable, resource discrimination remains closed, and wire pages keep
   * exactly data/next_page without a handwritten compatibility DTO.
   */
  it("projects Thread, Resource, usage, and cursor types only from the oracle", () => {
    expectTypeOf<SessionThread>().toEqualTypeOf<BetaManagedAgentsSessionThread>();
    expectTypeOf<SessionThreadUsage>().toEqualTypeOf<BetaManagedAgentsSessionThreadUsage>();
    expectTypeOf<SessionResource>().toEqualTypeOf<BetaManagedAgentsSessionResource>();
    expectTypeOf<ListSessionThreadsResponse>().toEqualTypeOf<Pick<
      BetaManagedAgentsSessionThreadsPageCursor,
      "data" | "next_page"
    >>();
    expectTypeOf<ListSessionResourcesResponse>().toEqualTypeOf<Pick<
      BetaManagedAgentsSessionResourcesPageCursor,
      "data" | "next_page"
    >>();
  });
});

describe("cloud product session bearer", () => {
  // Cause/effect decision table:
  // cloud session bearer -> Authorization header; no bearer -> cookie-only.
  // A localStorage management token is never consulted.
  beforeAll(() => {
    const storage = () => {
      const values = new Map<string, string>();
      return {
        clear: () => values.clear(),
        getItem: (key: string) => values.get(key) ?? null,
        removeItem: (key: string) => values.delete(key),
        setItem: (key: string, value: string) => values.set(key, value),
      };
    };
    Object.defineProperty(globalThis, "sessionStorage", { configurable: true, value: storage() });
    Object.defineProperty(globalThis, "localStorage", { configurable: true, value: storage() });
  });

  beforeEach(() => {
    globalThis.sessionStorage.clear();
    globalThis.localStorage.clear();
    setResolvedWorkspace("");
  });

  it("uses the short-lived IAM product token", () => {
    globalThis.sessionStorage.setItem("awaken.product.session-bearer", "cloud-token");
    expect(getToken()).toBe("cloud-token");
  });

  it("does not read a management bearer from local storage", () => {
    globalThis.localStorage.setItem("awaken.console.token", "legacy-token");
    expect(getToken()).toBe("");
  });

  it("treats unavailable browser storage as an absent credential", () => {
    const original = globalThis.sessionStorage;
    Object.defineProperty(globalThis, "sessionStorage", {
      configurable: true,
      get: () => { throw new DOMException("blocked", "SecurityError"); },
    });
    expect(getToken()).toBe("");
    Object.defineProperty(globalThis, "sessionStorage", {
      configurable: true,
      value: original,
    });
  });
});

describe("API beta cause/effect graph", () => {
  // Cause graph:
  //   API family ─┬─ memory ────────> memory beta only
  //               ├─ skills ────────> skills beta only
  //               ├─ files ─────────> Files beta only
  //               ├─ managed ───────> managed beta
  //               ├─ dreams ────────> managed + dreaming betas
  //               └─ admin/other ───> no beta
  //   workspace prefix ─────────────> does not change the selected family
  //   bearer / body / multipart ────> compose with, never replace, the beta
  const cases: Array<[string, string | undefined]> = [
    ["/v1/memory_stores", API_BETAS.memory],
    ["/v1/memory_stores/store-1/memories?view=full", API_BETAS.memory],
    ["/v1/workspaces/team%20a/memory_stores/store-1/memory_versions", API_BETAS.memory],
    ["/v1/skills", API_BETAS.skills],
    ["/v1/workspaces/team-a/skills/skill-1/versions/latest", API_BETAS.skills],
    ["/v1/sessions", API_BETAS.managed],
    ["/v1/workspaces/team-a/environments/env-1", API_BETAS.managed],
    ["/v1/deployments/run-1", API_BETAS.managed],
    ["/v1/dreams", `${API_BETAS.managed},${API_BETAS.dreaming}`],
    ["/v1/config/agents/agent-1", undefined],
    ["/v1/files", API_BETAS.files],
    ["/v1/workspaces/team-a/files?scope_id=sesn_1", API_BETAS.files],
  ];

  it.each(cases)("maps %s to its exact beta", (path, expected) => {
    expect(betaForPath(path)).toBe(expected);
  });

  afterEach(() => vi.unstubAllGlobals());

  it("sends the Memory beta with bearer and JSON content headers", async () => {
    globalThis.sessionStorage.setItem("awaken.product.session-bearer", "cloud-token");
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: [] }), {
      status: 200,
      headers: { "content-type": "application/json" },
    }));
    vi.stubGlobal("fetch", fetch);

    await api.post("/v1/memory_stores", { name: "project" });

    expect(fetch).toHaveBeenCalledOnce();
    const init = fetch.mock.calls[0][1] as RequestInit;
    expect(init.headers).toMatchObject({
      "anthropic-beta": API_BETAS.memory,
      authorization: "Bearer cloud-token",
      "content-type": "application/json",
    });
  });

  it("adds the Skills beta to multipart and byte transports without forcing content-type", async () => {
    const fetch = vi.fn()
      .mockResolvedValueOnce(new Response(JSON.stringify({ id: "skill-1" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      }))
      .mockResolvedValueOnce(new Response(new Uint8Array([1, 2, 3]), { status: 200 }));
    vi.stubGlobal("fetch", fetch);

    await api.uploadMany("/v1/skills", [{ path: "SKILL.md", blob: new Blob(["# Skill"]) }]);
    await api.bytes("/v1/skills/skill-1/versions/latest/files/SKILL.md");

    for (const call of fetch.mock.calls) {
      const headers = call[1]?.headers as Record<string, string>;
      expect(headers["anthropic-beta"]).toBe(API_BETAS.skills);
      expect(headers["content-type"]).toBeUndefined();
    }
  });

  it("issues application access with only the canonical server-owned grant fields", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({
      id: "aat_1",
      object: "application_access_token",
      token_type: "Bearer",
      access_token: "opaque-test-token", // awaken-allow(secret): -- inert response fixture
      expires_at: "2026-08-28T00:00:00Z",
      protocols: ["ai-sdk"],
      operations: ["thread.run", "thread.messages.read"],
    }), {
      status: 201,
      headers: { "content-type": "application/json" },
    }));
    vi.stubGlobal("fetch", fetch);

    await issueApplicationAccessToken({
      protocols: ["ai-sdk"],
      operations: ["thread.run", "thread.messages.read"],
      thread_bindings: [{ external_thread_id: "thread-1", managed_session_id: "sesn_1" }],
      expires_in_seconds: 300,
    });

    expect(JSON.parse(String((fetch.mock.calls[0][1] as RequestInit).body))).toEqual({
      protocols: ["ai-sdk"],
      operations: ["thread.run", "thread.messages.read"],
      thread_bindings: [{ external_thread_id: "thread-1", managed_session_id: "sesn_1" }],
      expires_in_seconds: 300,
    });
  });
});

describe("workspace identity cause/effect graph", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("never sends the presentation-only default label as an IAM target", () => {
    // Route scope > authenticated context > real named display fallback.
    expect(workspaceIdForRequest("default", "team-path", "team-session")).toBe("team-path");
    expect(workspaceIdForRequest("default", "", "workspace_local_1")).toBe("workspace_local_1");
    expect(workspaceIdForRequest("team-display", "", "")).toBe("team-display");
    expect(workspaceIdForRequest("default", "", "")).toBeUndefined();
  });

  it("addresses the first request from the route and ignores stale presentation storage", () => {
    // Decision table: C1 exact /w route, C2 stale local preference, C3 no
    // route. R1(C1+any C2)->encoded route Workspace; R2(!C1+C2)->unscoped
    // until the authenticated server context is resolved. localStorage is a
    // presentation preference and never an IAM target.
    expect(workspaceFromPath("/w/awaken%3Atenant/overview")).toBe("awaken:tenant");
    expect(workspaceFromPath("/w/%E0%A4%A/overview")).toBe("");
    globalThis.localStorage.setItem("awaken.console.workspace", "stale-workspace");
    vi.stubGlobal("location", { pathname: "/w/awaken%3Atenant/overview" });
    expect(ws("/v1/config/workspace-context")).toBe(
      "/v1/workspaces/awaken%3Atenant/config/workspace-context",
    );
    vi.stubGlobal("location", { pathname: "/w/default/overview" });
    expect(ws("/v1/config/workspace-context")).toBe("/v1/config/workspace-context");
    vi.stubGlobal("location", { pathname: "/" });
    expect(ws("/v1/config/workspace-context")).toBe("/v1/config/workspace-context");
  });
});

describe("structured API failure evidence", () => {
  afterEach(() => vi.unstubAllGlobals());

  it.each([
    ["503", "9007199254740993"],
    ["409", undefined],
  ] as const)("retains original Environment commit facts on %s without replaying an unkeyed write", async (status, revision) => {
    // DT-ENV-RECEIPT: C1 definition committed but registration pending -> id
    // and exact decimal u64 revision survive transport; C2 legacy retained id
    // without revision -> do not invent a version. Neither failure rolls back
    // the definition or authorizes another unkeyed POST. The API owner performs
    // one request only; the surface chooses keyed replay or read-only review.
    const fetch = vi.fn().mockResolvedValue(new Response(null, {
      status: Number(status), headers: {
        "x-awaken-command-status": "committed", "x-awaken-environment-id": "env-original",
        ...(revision ? { "x-awaken-environment-revision": revision } : {}), "x-should-retry": "false",
      },
    }));
    vi.stubGlobal("fetch", fetch);
    const error = await api.post("/v1/environments", { name: "original" }).catch(cause => cause);
    expect(error).toMatchObject({ environmentCommit: { id: "env-original", ...(revision ? { revision } : {}) } });
    expect((error as ApiClientError).environmentCommit?.revision).toBe(revision);
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("does not fabricate Environment commit evidence from incomplete headers", async () => {
    // E3 missing committed marker or missing identity -> ordinary typed error,
    // never a claim of saved data.
    for (const headers of [
      { "x-awaken-environment-id": "env-unconfirmed" },
      { "x-awaken-command-status": "committed" },
    ] as Record<string, string>[]) {
      vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(null, { status: 503, headers })));
      const error = await api.post("/v1/environments", {}).catch(cause => cause);
      expect((error as ApiClientError).environmentCommit).toBeUndefined();
    }
  });

  it.each(["1.5", "-1", "NaN"])("does not fabricate a revision from %s", async revision => {
    // R4 valid committed identity + non-u64 revision -> retain the id only.
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(null, { status: 503, headers: {
      "x-awaken-command-status": "committed", "x-awaken-environment-id": "env-original", "x-awaken-environment-revision": revision,
    } })));
    const error = await api.post("/v1/environments", {}).catch(cause => cause);
    expect((error as ApiClientError).environmentCommit).toEqual({ id: "env-original" });
  });

  it("preserves RFC problem code, detail and transport correlation", async () => {
    // Cause/effect rule: C1 non-2xx carries RFC problem fields; C2 ingress adds
    // x-request-id; E1 ApiClientError keeps status/code/detail/requestId so the
    // UI decision table can select an action without string parsing.
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(JSON.stringify({
      code: "publication_conflict",
      title: "Publication conflict",
      detail: "refresh revision 7",
    }), {
      status: 409,
      headers: { "content-type": "application/problem+json", "x-request-id": "req-7" },
    })));

    const error = await api.get("/v1/config/agents/a").catch((cause) => cause);
    expect(error).toBeInstanceOf(ApiClientError);
    if (!(error instanceof ApiClientError)) {
      throw new Error("expected structured API client failure");
    }
    expect(error).toMatchObject({
      status: 409,
      code: "publication_conflict",
      requestId: "req-7",
    });
    expect(error.message).toContain("refresh revision 7");
  });

  it("surfaces typed config-extension errors without a redundant outer type", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(JSON.stringify({
      error: { type: "invalid_request_error", message: "private endpoint rejected" },
    }), { status: 400, headers: { "content-type": "application/json" } })));

    const error = await api.put("/v1/config/webhook-subscriptions/wh_1", {}).catch((cause) => cause);
    expect(error).toMatchObject({
      status: 400,
      code: "invalid_request_error",
      message: "private endpoint rejected",
    });
  });

  it("turns every expired bearer into one browser-wide sign-in transition", async () => {
    const events = new EventTarget();
    const listener = vi.fn();
    events.addEventListener(AUTHENTICATION_REQUIRED_EVENT, listener);
    vi.stubGlobal("window", events);
    globalThis.sessionStorage.setItem("awaken.product.session-bearer", "expired-token");
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(JSON.stringify({
      type: "error",
      error: { type: "authentication_error", message: "session expired" },
    }), { status: 401, headers: { "content-type": "application/json" } })));

    const error = await api.get("/v1/session").catch((cause) => cause);

    expect(error).toMatchObject({ status: 401, code: "authentication_error" });
    expect(getToken()).toBe("");
    expect(listener).toHaveBeenCalledOnce();
  });
});


describe("Managed event stream transport", () => {
  afterEach(() => vi.unstubAllGlobals());
  it.each(["/v1/workspaces/w/sessions/s/events/stream", "https://console.test/v1/workspaces/w/sessions/s/events/stream"])("delivers named SSE events with canonical headers: %s", async (path) => {
    // S1 same-origin + management identity -> same beta/bearer/cookie contract
    // as GET; S2 named SSE frame -> exact event; S3 close -> no reconnect.
    vi.stubGlobal("location", { origin: "https://console.test" });
    vi.stubGlobal("sessionStorage", { getItem: () => "management-fixture" });
    const fetch = vi.fn().mockResolvedValue(new Response('event: session.status_idle\ndata: {"id":"frame-1"}\n\n', { headers: { "content-type": "text/event-stream" } }));
    vi.stubGlobal("fetch", fetch);
    const source = openManagedEventSource(path);
    try {
      const event = await new Promise<MessageEvent>((resolve, reject) => {
        source.addEventListener("session.status_idle", resolve);
        source.onerror = reject;
      });
      expect(JSON.parse(event.data)).toEqual({ id: "frame-1" });
      const [url, init] = fetch.mock.calls[0];
      expect(String(url)).toBe("https://console.test/v1/workspaces/w/sessions/s/events/stream");
      expect(new Headers(init.headers).get("anthropic-beta")).toContain("managed-agents-2026-04-01");
      expect(new Headers(init.headers).get("authorization")).toBe("Bearer management-fixture");
      expect(init.credentials).toBe("same-origin"); expect(init.redirect).toBe("error");
    } finally { source.close(); }
    expect(source.readyState).toBe(2);
  });
  it("rejects a foreign stream before sending credentials", () => {
    // S4 foreign origin -> no request, no authority delegation.
    vi.stubGlobal("location", { origin: "https://console.test" });
    const fetch = vi.fn(); vi.stubGlobal("fetch", fetch);
    expect(() => openManagedEventSource("https://foreign.test/events")).toThrow(/Console origin/);
    expect(fetch).not.toHaveBeenCalled();
  });
  it("401 closes the stream and uses the shared authentication boundary", async () => {
    // S6 expired identity -> remove bearer, notify the existing auth boundary,
    // and close the stream rather than retrying with that rejected identity.
    vi.stubGlobal("location", { origin: "https://console.test" });
    const removeItem = vi.fn(); vi.stubGlobal("sessionStorage", { getItem: () => "expired", removeItem });
    const target = new EventTarget(); const required = vi.fn();
    target.addEventListener(AUTHENTICATION_REQUIRED_EVENT, required); vi.stubGlobal("window", target);
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(null, { status: 401 })));
    const source = openManagedEventSource("/v1/sessions/s/events/stream");
    try { await new Promise<void>((resolve) => { source.onerror = () => resolve(); }); }
    finally { source.close(); }
    expect(removeItem).toHaveBeenCalledWith("awaken.product.session-bearer");
    expect(required).toHaveBeenCalledOnce(); expect(source.readyState).toBe(2);
  });
  it("closing a pending stream aborts its request", () => {
    // S5 unmount with pending transport -> actual fetch abort, not a detached
    // request carrying management credentials after the observer is gone.
    vi.stubGlobal("location", { origin: "https://console.test" });
    let signal: AbortSignal | undefined;
    vi.stubGlobal("fetch", (_input: unknown, init: RequestInit) => { signal = init.signal as AbortSignal; return new Promise(() => {}); });
    const source = openManagedEventSource("/v1/sessions/s/events/stream");
    source.close(); expect(signal?.aborted).toBe(true);
  });
});
