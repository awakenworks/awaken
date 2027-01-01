import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  AwakenApiError,
  AwakenBrowserUsageError,
  AwakenValidationError,
  createAwakenServerClient,
  createClientTokenHandler,
} from "../dist/index.js";

const SECRET_KEY = "awaken_sk_live_do_not_leak_999";

function mockTokenPayload(overrides = {}) {
  return {
    id: "aat_01960000000070008000000000000001",
    object: "client_token",
    token_type: "Bearer",
    access_token: "fixture-client-token", // awaken-allow(secret): synthetic unit-test fixture
    expires_at: "2030-01-01T00:15:00Z",
    session_id: "sesn_created_1",
    external_thread_id: "chat_1",
    protocols: ["ai-sdk", "ag-ui"],
    operations: ["thread.run", "thread.messages.read"],
    endpoints: {
      ai_sdk: "/v1/ai-sdk/threads/chat_1/runs",
      ag_ui: "/v1/ag-ui",
    },
    ...overrides,
  };
}

describe("DT-SERVER-ENV & DT-BROWSER-EXPORT: mechanism-level browser refusal", () => {
  it("E1/E2: refuses client and handler construction when window or document exists", () => {
    assert.throws(
      () =>
        createAwakenServerClient({
          baseUrl: "http://127.0.0.1:8080",
          apiKey: SECRET_KEY,
          runtimeProbe: () => ({ hasWindow: true, hasDocument: false }),
        }),
      AwakenBrowserUsageError,
    );
    assert.throws(
      () =>
        createClientTokenHandler({
          baseUrl: "http://127.0.0.1:8080",
          apiKey: SECRET_KEY,
          runtimeProbe: () => ({ hasWindow: false, hasDocument: true }),
          authorize: () => null,
        }),
      AwakenBrowserUsageError,
    );
  });

  it("E3: re-checks server runtime on every request before fetch", async () => {
    let browser = false;
    let fetchCalls = 0;
    const client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      runtimeProbe: () => ({ hasWindow: browser, hasDocument: false }),
      fetch: async () => {
        fetchCalls += 1;
        return new Response(JSON.stringify(mockTokenPayload()), { status: 201 });
      },
    });
    browser = true;
    await assert.rejects(
      () => client.suspendSandbox("sesn_1"),
      AwakenBrowserUsageError,
    );
    assert.equal(fetchCalls, 0);
  });

  it("E4: browser conditional-export entry fails closed on import", async () => {
    await assert.rejects(
      () => import("../dist/browser-refusal.js"),
      AwakenBrowserUsageError,
    );
  });
});

describe("DT-TOKEN-INPUT: validation and wire contract", () => {
  it("T1/T2/T3: rejects invalid inputs before making any fetch call", async () => {
    let fetchCalls = 0;
    const client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080/",
      apiKey: SECRET_KEY,
      fetch: async () => {
        fetchCalls += 1;
        return new Response(null, { status: 500 });
      },
    });

    const badCases = [
      // T1: both sessionId and createSession
      { externalThreadId: "t1", sessionId: "s1", createSession: { agent: "a1" } },
      // T2: neither
      { externalThreadId: "t1" },
      // T3: blank thread, TTL > 900, TTL 0, empty protocols, bad idempotency key
      { externalThreadId: "   ", sessionId: "s1" },
      { externalThreadId: "t1", sessionId: "s1", expiresInSeconds: 901 },
      { externalThreadId: "t1", sessionId: "s1", expiresInSeconds: 0 },
      { externalThreadId: "t1", sessionId: "s1", protocols: [] },
      { externalThreadId: "t1", sessionId: "s1", operations: [] },
      { externalThreadId: "t1", createSession: { agent: "  " } },
      { externalThreadId: "t1", createSession: { agent: "a1" }, idempotencyKey: "has space" },
    ];
    for (const bad of badCases) {
      await assert.rejects(
        () => client.issueClientToken(bad),
        AwakenValidationError,
      );
    }
    assert.throws(
      () => createAwakenServerClient({ baseUrl: "http://user:pass@127.0.0.1:8080", apiKey: SECRET_KEY }),
      AwakenValidationError,
    );
    assert.equal(fetchCalls, 0);
  });

  it("T4/T5: routes createSession via canonical POST /v1/sessions + /v1/awaken/sessions/{id}/tokens and falls back for legacy owner", async () => {
    const seen = [];
    const client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080/",
      apiKey: SECRET_KEY,
      workspaceId: "ws_prod",
      fetch: async (url, init) => {
        seen.push({
          url: String(url),
          method: init?.method,
          redirect: init?.redirect,
          headers: Object.fromEntries(new Headers(init?.headers).entries()),
          body: init?.body ? JSON.parse(String(init.body)) : undefined,
        });
        if (String(url).endsWith("/v1/sessions")) {
          return new Response(JSON.stringify({ id: "sesn_created_1", type: "session" }), {
            status: 201,
          });
        }
        if (String(url).endsWith("/v1/awaken/sessions/sesn_created_1/tokens")) {
          return new Response(
            JSON.stringify(mockTokenPayload({ session_id: "sesn_created_1" })),
            { status: 201 },
          );
        }
        if (String(url).endsWith("/v1/awaken/client-sessions")) {
          return new Response(
            JSON.stringify({
              id: "sesn_legacy_1",
              object: "client_session",
              agent_id: "agt_support",
              environment_id: "env_default",
              status: "idle",
              external_thread_id: "chat_legacy",
              owner: { user_id: "u1" },
              metadata: {},
              created_at: "2030-01-01T00:00:00Z",
              updated_at: "2030-01-01T00:00:00Z",
              client_token: mockTokenPayload({ session_id: "sesn_legacy_1" }),
            }),
            { status: 201 },
          );
        }
        return new Response(JSON.stringify(mockTokenPayload({ session_id: "sesn_existing" })), {
          status: 201,
        });
      },
    });

    const created = await client.issueClientToken({
      externalThreadId: "chat_1",
      createSession: { agent: { id: "agt_support", version: 3 }, title: "Help" },
      idempotencyKey: "user1:chat_1:init",
    });
    assert.equal(created.session_id, "sesn_created_1");
    assert.equal(seen[0].url, "http://127.0.0.1:8080/v1/sessions");
    assert.equal(seen[0].method, "POST");
    assert.equal(seen[0].redirect, "error");
    assert.equal(seen[0].headers["authorization"], `Bearer ${SECRET_KEY}`);
    assert.equal(seen[0].headers["anthropic-workspace-id"], "ws_prod");
    assert.equal(seen[0].headers["anthropic-beta"], "managed-agents-2026-04-01");
    assert.equal(seen[0].headers["idempotency-key"], "user1:chat_1:init");
    assert.deepEqual(seen[0].body, {
      agent: { id: "agt_support", type: "agent", version: 3 },
      environment_id: "env_default",
      title: "Help",
    });
    assert.equal(seen[1].url, "http://127.0.0.1:8080/v1/awaken/sessions/sesn_created_1/tokens");
    assert.deepEqual(seen[1].body, {
      external_thread_id: "chat_1",
    });

    await client.issueClientToken({
      externalThreadId: "chat_1",
      sessionId: "sesn_existing",
      protocols: ["ai-sdk"],
      expiresInSeconds: 600,
    });
    assert.equal(seen[2].url, "http://127.0.0.1:8080/v1/awaken/sessions/sesn_existing/tokens");
    assert.deepEqual(seen[2].body, {
      external_thread_id: "chat_1",
      protocols: ["ai-sdk"],
      expires_in_seconds: 600,
    });

    // Legacy owner field keeps backwards-compatible fallback to /v1/awaken/client-sessions.
    const legacy = await client.issueClientToken({
      externalThreadId: "chat_legacy",
      createSession: { agent: "agt_support", owner: { userId: "u1" } },
    });
    assert.equal(legacy.session_id, "sesn_legacy_1");
    assert.equal(seen[3].url, "http://127.0.0.1:8080/v1/awaken/client-sessions");
  });

  it("T6/T7: fails closed on malformed JSON or upstream Problem Details without leaking apiKey", async () => {
    const malformedClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => new Response(JSON.stringify({ ok: true }), { status: 201 }),
    });
    await assert.rejects(
      () => malformedClient.issueClientToken({ externalThreadId: "t1", sessionId: "s1" }),
      AwakenApiError,
    );

    const conflictClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () =>
        new Response(
          JSON.stringify({
            type: "about:blank",
            title: "Conflict",
            status: 409,
            detail: "bound Managed Session is not runnable",
          }),
          { status: 409 },
        ),
    });
    await assert.rejects(
      () => conflictClient.issueClientToken({ externalThreadId: "t1", sessionId: "s1" }),
      (err) => {
        assert(err instanceof AwakenApiError);
        assert.equal(err.status, 409);
        assert.match(err.detail, /not runnable/);
        assert(!err.message.includes(SECRET_KEY));
        return true;
      },
    );
  });
});

describe("DT-BFF-HANDLER: Web-standard BFF route handler", () => {
  it("H1/H2/H3: rejects non-POST, invalid JSON, blank threadId, and unauthorized users with 0 Awaken calls", async () => {
    let upstreamCalls = 0;
    const handler = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => {
        upstreamCalls += 1;
        return new Response(JSON.stringify(mockTokenPayload()), { status: 201 });
      },
      authorize: (req) => (req.headers.get("x-user") === "alice" ? { sessionId: "sesn_1" } : null),
    });

    const rGet = await handler(new Request("https://app.test/api/token", { method: "GET" }));
    assert.equal(rGet.status, 405);
    assert.equal(rGet.headers.get("allow"), "POST");
    assert.equal(rGet.headers.get("cache-control"), "no-store");

    const rBadJson = await handler(
      new Request("https://app.test/api/token", { method: "POST", body: "not-json" }),
    );
    assert.equal(rBadJson.status, 400);

    const rBlank = await handler(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "   " }),
      }),
    );
    assert.equal(rBlank.status, 400);

    const rUnauth = await handler(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_1" }),
      }),
    );
    assert.equal(rUnauth.status, 401);
    assert.equal(rUnauth.headers.get("cache-control"), "no-store");
    assert.equal(upstreamCalls, 0);
  });

  it("H4/H5/H6: attaches existing session, creates new session with onSessionCreated, and coalesces identical idempotencyKey flights", async () => {
    let createdSessions = 0;
    const createdEvents = [];
    const handler = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url) => {
        await new Promise((r) => setTimeout(r, 25));
        if (String(url).endsWith("/v1/sessions")) {
          createdSessions += 1;
          return new Response(JSON.stringify({ id: `sesn_${createdSessions}`, type: "session" }), {
            status: 201,
          });
        }
        const match = String(url).match(/\/sessions\/([^/]+)\/tokens$/);
        const sid = match ? match[1] : `sesn_${createdSessions}`;
        return new Response(JSON.stringify(mockTokenPayload({ session_id: sid })), {
          status: 201,
        });
      },
      authorize: (req, { externalThreadId }) => {
        const mode = req.headers.get("x-mode");
        if (mode === "existing") return { sessionId: "sesn_old" };
        const user = req.headers.get("x-user");
        return {
          createSession: { agent: "agt_support" },
          ...(user ? { idempotencyKey: `${user}:${externalThreadId}:init` } : {}),
        };
      },
      onSessionCreated: async (ev) => {
        createdEvents.push(ev.sessionId);
      },
    });

    // H4: existing session omits session_id from browser response and skips onSessionCreated
    const rExisting = await handler(
      new Request("https://app.test/api/token", {
        method: "POST",
        headers: { "x-mode": "existing" },
        body: JSON.stringify({ externalThreadId: "chat_1" }),
      }),
    );
    assert.equal(rExisting.status, 200);
    assert.equal(rExisting.headers.get("cache-control"), "no-store");
    const existingBody = await rExisting.json();
    assert.equal(existingBody.access_token, "fixture-client-token");
    assert.equal("session_id" in existingBody, false);
    assert.equal(createdEvents.length, 0);

    // H5/H6: two concurrent identical create calls with same user+idempotencyKey coalesce into 1 session create
    createdSessions = 0;
    const [c1, c2] = await Promise.all([
      handler(
        new Request("https://app.test/api/token", {
          method: "POST",
          headers: { "x-user": "alice" },
          body: JSON.stringify({ external_thread_id: "chat_1" }),
        }),
      ),
      handler(
        new Request("https://app.test/api/token", {
          method: "POST",
          headers: { "x-user": "alice" },
          body: JSON.stringify({ external_thread_id: "chat_1" }),
        }),
      ),
    ]);
    assert.equal(c1.status, 200);
    assert.equal(c2.status, 200);
    assert.equal(createdSessions, 1);
    assert.deepEqual(createdEvents, ["sesn_1"]);

    // Distinct callers with no idempotencyKey never share a flight
    createdSessions = 0;
    await Promise.all([
      handler(
        new Request("https://app.test/api/token", {
          method: "POST",
          body: JSON.stringify({ external_thread_id: "shared_name" }),
        }),
      ),
      handler(
        new Request("https://app.test/api/token", {
          method: "POST",
          body: JSON.stringify({ external_thread_id: "shared_name" }),
        }),
      ),
    ]);
    assert.equal(createdSessions, 2);
  });

  it("H7/H8: hides internal DB errors and upstream secret details on failure", async () => {
    const dbFailHandler = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url) =>
        String(url).endsWith("/v1/sessions")
          ? new Response(JSON.stringify({ id: "sesn_db_fail", type: "session" }), { status: 201 })
          : new Response(JSON.stringify(mockTokenPayload({ session_id: "sesn_db_fail" })), {
              status: 201,
            }),
      authorize: () => ({ createSession: { agent: "agt_support" } }),
      onSessionCreated: () => {
        throw new Error(`pg password=supersecret ${SECRET_KEY}`);
      },
    });
    const rDb = await dbFailHandler(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_1" }),
      }),
    );
    assert.equal(rDb.status, 500);
    const dbText = await rDb.text();
    assert(!dbText.includes("supersecret"));
    assert(!dbText.includes(SECRET_KEY));
  });
});

describe("DT-SANDBOX-SUSPEND & revocation", () => {
  it("S1/S2/S3/S4: handles 200 hibernated, 202 suspending, 409 conflict, and DELETE revoke", async () => {
    let call = 0;
    const client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url, init) => {
        call += 1;
        if (init?.method === "DELETE") {
          assert.equal(String(url), "http://127.0.0.1:8080/v1/awaken/client-tokens/aat_123");
          return new Response(null, { status: 204 });
        }
        assert.equal(String(url), "http://127.0.0.1:8080/v1/awaken/sessions/sesn_1/sandbox/suspend");
        if (call === 1) {
          return new Response(
            JSON.stringify({
              session_id: "sesn_1",
              sandbox_state: "hibernated",
              checkpoint_id: "chk_abc",
            }),
            { status: 200 },
          );
        }
        if (call === 2) {
          return new Response(
            JSON.stringify({ session_id: "sesn_1", sandbox_state: "suspending" }),
            { status: 202 },
          );
        }
        return new Response(
          JSON.stringify({ status: 409, detail: "Session has an active Run" }),
          { status: 409 },
        );
      },
    });

    const hib = await client.suspendSandbox("sesn_1");
    assert.deepEqual(hib, {
      sessionId: "sesn_1",
      sandboxState: "hibernated",
      checkpointId: "chk_abc",
      accepted: false,
    });

    const suspending = await client.suspendSandbox("sesn_1");
    assert.deepEqual(suspending, {
      sessionId: "sesn_1",
      sandboxState: "suspending",
      accepted: true,
    });

    await assert.rejects(
      () => client.suspendSandbox("sesn_1"),
      (err) => err instanceof AwakenApiError && err.status === 409,
    );

    await client.revokeClientToken("aat_123");
  });
});

describe("DT-NON-HAPPY: timeout, abort, redirect refusal, coalesced recovery, and browser bundling", () => {
  it("T8/T9: enforces timeoutMs, external AbortSignal, and redirect:'error' without leaking apiKey", async () => {
    let observedRedirect;
    const slowClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      timeoutMs: 25,
      fetch: (_url, init) => {
        observedRedirect = init?.redirect;
        return new Promise((_resolve, reject) => {
          // Simulate an open socket handle so Node's unref'd AbortSignal.timeout fires.
          const openSocket = setTimeout(() => reject(new Error("socket-should-have-timed-out")), 5000);
          init?.signal?.addEventListener(
            "abort",
            () => {
              clearTimeout(openSocket);
              reject(init.signal.reason);
            },
            { once: true },
          );
        });
      },
    });
    await assert.rejects(
      () => slowClient.issueClientToken({ externalThreadId: "chat_t", sessionId: "sesn_1" }),
      (err) => err?.name === "TimeoutError" || err?.name === "AbortError",
    );
    assert.equal(observedRedirect, "error");

    const preAborted = new AbortController();
    preAborted.abort(new Error("caller-cancelled"));
    let fetchCount = 0;
    const cancelClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (_url, init) => {
        fetchCount += 1;
        init?.signal?.throwIfAborted();
        return new Response(JSON.stringify(mockTokenPayload()), { status: 201 });
      },
    });
    await assert.rejects(
      () =>
        cancelClient.issueClientToken(
          { externalThreadId: "chat_c", sessionId: "sesn_1" },
          { signal: preAborted.signal },
        ),
      /caller-cancelled/,
    );
    assert.equal(fetchCount, 1);

    const redirectClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (_url, init) => {
        assert.equal(init?.redirect, "error");
        throw new TypeError("fetch failed: redirect mode is error");
      },
    });
    await assert.rejects(
      () => redirectClient.issueClientToken({ externalThreadId: "chat_r", sessionId: "sesn_1" }),
      (err) => err instanceof TypeError && !String(err.message).includes(SECRET_KEY),
    );
  });

  it("T10: attaches safe default timeout, fails closed on truncated 200 JSON, non-JSON 502 HTML, and oversized responses", async () => {
    let observedDefaultSignal;
    const defaultTimeoutClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (_url, init) => {
        observedDefaultSignal = init?.signal;
        return new Response(JSON.stringify({ offerings: [] }), { status: 200 });
      },
    });
    assert.deepEqual(await defaultTimeoutClient.listActiveCatalogModels(), []);
    assert.ok(
      observedDefaultSignal instanceof AbortSignal,
      "AwakenServerClient must always attach a default timeout AbortSignal when timeoutMs is omitted",
    );

    const truncatedClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => new Response('{"offerings":[{"model_id":"partial"', { status: 200 }),
    });
    await assert.rejects(
      () => truncatedClient.listActiveCatalogModels(),
      (err) => err instanceof AwakenApiError && err.status === 200 && /non-JSON/.test(err.message),
    );

    const htmlErrorClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () =>
        new Response("<html><body>502 Bad Gateway</body></html>", {
          status: 502,
          statusText: "Bad Gateway",
          headers: { "content-type": "text/html" },
        }),
    });
    await assert.rejects(
      () => htmlErrorClient.listActiveCatalogModels(),
      (err) => err instanceof AwakenApiError && err.status === 502,
    );

    const oversizedClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () =>
        new Response("{}", {
          status: 200,
          headers: { "content-length": String(64 * 1024 * 1024) },
        }),
    });
    await assert.rejects(
      () => oversizedClient.listActiveCatalogModels(),
      (err) => err instanceof AwakenApiError && /byte limit/.test(err.message),
    );
  });

  it("H9: coalesced failure clears inFlight for retry and isolates caller abort from siblings", async () => {
    let sessionAttempts = 0;
    const failThenRecover = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url) => {
        await new Promise((r) => setTimeout(r, 15));
        if (String(url).endsWith("/v1/sessions")) {
          sessionAttempts += 1;
          if (sessionAttempts === 1) {
            return new Response(JSON.stringify({ status: 503, detail: "transient" }), {
              status: 503,
            });
          }
          return new Response(JSON.stringify({ id: "sesn_recovered", type: "session" }), {
            status: 201,
          });
        }
        return new Response(JSON.stringify(mockTokenPayload({ session_id: "sesn_recovered" })), {
          status: 201,
        });
      },
      authorize: () => ({ createSession: { agent: "agt_support" }, idempotencyKey: "k_retry" }),
    });
    const [f1, f2] = await Promise.all([
      failThenRecover(
        new Request("https://app.test/api/token", {
          method: "POST",
          body: JSON.stringify({ external_thread_id: "chat_retry" }),
        }),
      ),
      failThenRecover(
        new Request("https://app.test/api/token", {
          method: "POST",
          body: JSON.stringify({ external_thread_id: "chat_retry" }),
        }),
      ),
    ]);
    assert.equal(f1.status, 502);
    assert.equal(f2.status, 502);
    assert.equal(sessionAttempts, 1);
    const recovered = await failThenRecover(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_retry" }),
      }),
    );
    assert.equal(recovered.status, 200);
    assert.equal(sessionAttempts, 2);

    // Caller 1 aborts mid-flight; coalesced Caller 2 must still succeed!
    let sharedCalls = 0;
    const abortIsolated = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url) => {
        await new Promise((r) => setTimeout(r, 25));
        if (String(url).endsWith("/v1/sessions")) {
          sharedCalls += 1;
          return new Response(JSON.stringify({ id: "sesn_iso", type: "session" }), {
            status: 201,
          });
        }
        return new Response(JSON.stringify(mockTokenPayload({ session_id: "sesn_iso" })), {
          status: 201,
        });
      },
      authorize: () => ({ createSession: { agent: "agt_support" }, idempotencyKey: "k_iso" }),
    });
    const ac1 = new AbortController();
    const p1 = abortIsolated(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_iso" }),
        signal: ac1.signal,
      }),
    );
    const p2 = abortIsolated(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_iso" }),
      }),
    );
    setTimeout(() => ac1.abort(new Error("tab-closed")), 5);
    const [r1, r2] = await Promise.all([p1, p2]);
    assert.equal(r1.status, 500);
    assert.equal(r2.status, 200);
    assert.equal(sharedCalls, 1);
  });

  it("E5: real browser bundler (esbuild platform=browser) selects browser-refusal.js and throws on load", async () => {
    const { createRequire } = await import("node:module");
    const webReq = createRequire(new URL("../../../web/package.json", import.meta.url));
    const viteReq = createRequire(webReq.resolve("vite"));
    const esbuild = viteReq("esbuild");
    const pkgRoot = new URL("..", import.meta.url).pathname;
    const bundled = await esbuild.build({
      stdin: {
        contents: 'import { createAwakenServerClient } from "@awaken/server"; console.log(createAwakenServerClient);',
        resolveDir: pkgRoot,
        loader: "js",
      },
      bundle: true,
      write: false,
      platform: "browser",
      conditions: ["browser"],
      format: "iife",
      logLevel: "silent",
    });
    const code = bundled.outputFiles[0].text;
    assert.match(code, /AwakenBrowserUsageError/);
    assert.doesNotMatch(code, /\/v1\/awaken\/client-sessions/);
    assert.doesNotMatch(code, /\/v1\/awaken\/client-tokens/);
    assert.throws(() => new Function(code)(), /trusted backend/i);
  });
});

describe("DT-CLIENT-SESSIONS & CATALOG: canonical Awaken Web/Control extensions", () => {
  it("CS1: lists active catalog models (status === 'active') and executes Client Session CRUD, pagination, confirm, suspend, trace & token revoke", async () => {
    const calls = [];
    const client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      workspaceId: "ws_1",
      fetch: async (url, init) => {
        const u = new URL(String(url));
        const method = init?.method || "GET";
        const body = init?.body ? JSON.parse(String(init.body)) : undefined;
        calls.push({ method, path: u.pathname + u.search, body });
        if (method === "GET" && u.pathname === "/v1/config/catalog") {
          return new Response(
            JSON.stringify({
              offerings: [
                { model_id: "disabled-m", status: "unavailable" },
                { model_id: "ready-m", provider_id: "deepseek", status: "active" },
              ],
            }),
            { status: 200 },
          );
        }
        if (method === "POST" && u.pathname === "/v1/awaken/client-sessions") {
          return new Response(
            JSON.stringify({
              id: "sesn_cs_1",
              object: "client_session",
              agent_id: "agt_1",
              environment_id: "env_default",
              status: "idle",
              external_thread_id: "thr_cs_1",
              title: body.title,
              owner: body.owner,
              metadata: body.metadata || {},
              created_at: "2030-01-01T00:00:00Z",
              updated_at: "2030-01-01T00:00:00Z",
              client_token: mockTokenPayload({ session_id: "sesn_cs_1", external_thread_id: "thr_cs_1" }),
            }),
            { status: 201 },
          );
        }
        if (method === "GET" && u.pathname === "/v1/awaken/client-sessions") {
          return new Response(
            JSON.stringify({
              object: "list",
              data: [
                {
                  id: "sesn_cs_1",
                  object: "client_session",
                  agent_id: "agt_1",
                  environment_id: "env_default",
                  status: "idle",
                  external_thread_id: "thr_cs_1",
                  owner: { user_id: "u_alice" },
                  metadata: {},
                  created_at: "2030-01-01T00:00:00Z",
                  updated_at: "2030-01-01T00:00:00Z",
                },
              ],
              next_cursor: "cur_next_1",
              has_more: true,
            }),
            { status: 200 },
          );
        }
        if (method === "GET" && u.pathname === "/v1/awaken/client-sessions/sesn_cs_1") {
          return new Response(
            JSON.stringify({
              id: "sesn_cs_1",
              object: "client_session",
              agent_id: "agt_1",
              environment_id: "env_default",
              status: "idle",
              external_thread_id: "thr_cs_1",
              owner: { user_id: "u_alice" },
              metadata: {},
              created_at: "2030-01-01T00:00:00Z",
              updated_at: "2030-01-01T00:00:00Z",
            }),
            { status: 200 },
          );
        }
        if (method === "PATCH" && u.pathname === "/v1/awaken/client-sessions/sesn_cs_1") {
          return new Response(
            JSON.stringify({
              id: "sesn_cs_1",
              object: "client_session",
              agent_id: "agt_1",
              environment_id: "env_default",
              status: "idle",
              external_thread_id: "thr_cs_1",
              title: body.title,
              owner: { user_id: "u_alice" },
              metadata: {},
              created_at: "2030-01-01T00:00:00Z",
              updated_at: "2030-01-01T00:01:00Z",
            }),
            { status: 200 },
          );
        }
        if (method === "POST" && u.pathname === "/v1/awaken/client-sessions/sesn_cs_1/confirm") {
          return new Response(null, { status: 200 });
        }
        if (method === "POST" && u.pathname === "/v1/awaken/sessions/sesn_cs_1/suspend") {
          return new Response(
            JSON.stringify({ session_id: "sesn_cs_1", sandbox_state: "hibernated" }),
            { status: 200 },
          );
        }
        if (method === "GET" && u.pathname === "/v1/awaken/client-sessions/sesn_cs_1/trace") {
          return new Response(
            JSON.stringify({
              session_id: "sesn_cs_1",
              status: "idle",
              event_count: 2,
              truncated: true,
              next_page: "ev_cursor_2",
              usage: {},
              tool_calls: [],
              events: [{ id: "ev_1" }, { id: "ev_2" }],
            }),
            { status: 200 },
          );
        }
        if (method === "DELETE" && u.pathname === "/v1/awaken/sessions/sesn_cs_1/tokens/aat_9") {
          return new Response(null, { status: 204 });
        }
        if (method === "DELETE" && u.pathname === "/v1/awaken/client-sessions/sesn_cs_1") {
          return new Response(null, { status: 204 });
        }
        return new Response(JSON.stringify({ detail: `unexpected ${method} ${u.pathname}` }), { status: 404 });
      },
    });

    const models = await client.listActiveCatalogModels();
    assert.deepEqual(models.map((m) => m.model_id), ["ready-m"]);

    const created = await client.createClientSession({
      agent: { id: "agt_1", version: 2 },
      title: "Support Chat",
      owner: { userId: "u_alice", tenantId: "t_acme" },
      clientAccess: { protocols: ["ai-sdk"], expiresInSeconds: 300 },
    });
    assert.equal(created.id, "sesn_cs_1");
    assert.equal(created.client_token?.access_token, "fixture-client-token");

    const listed = await client.listClientSessions({ userId: "u_alice", limit: 10, cursor: "cur_0" });
    assert.equal(listed.data.length, 1);
    assert.equal(listed.has_more, true);
    assert.equal(listed.next_cursor, "cur_next_1");
    assert.equal("client_token" in listed.data[0], false);

    const fetched = await client.getClientSession("sesn_cs_1");
    assert.equal(fetched.id, "sesn_cs_1");

    const updated = await client.updateClientSession("sesn_cs_1", { title: "Renamed" });
    assert.equal(updated.title, "Renamed");

    await client.confirmClientSessionTool("sesn_cs_1", { toolUseId: "tool_1", result: "allow" });
    const sus = await client.suspendClientSession("sesn_cs_1");
    assert.equal(sus.sandboxState, "hibernated");

    const trace = await client.getClientSessionTrace("sesn_cs_1", { limit: 2 });
    assert.equal(trace.event_count, 2);
    assert.equal(trace.truncated, true);
    assert.equal(trace.next_page, "ev_cursor_2");

    await client.revokeClientSessionToken("sesn_cs_1", "aat_9");
    await client.archiveClientSession("sesn_cs_1");
    assert.ok(calls.some((c) => c.path.includes("user_id=u_alice") && c.path.includes("cursor=cur_0")));
    assert.ok(calls.some((c) => c.path === "/v1/awaken/client-sessions/sesn_cs_1/trace?limit=2"));
  });

  it("canonical user-blind session tokens, suspend, and agent extensions APIs", async () => {
    const calls = [];
    const client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url, init) => {
        const u = new URL(String(url));
        const method = init?.method ?? "GET";
        const body = init?.body ? JSON.parse(String(init.body)) : undefined;
        calls.push({ method, path: u.pathname, body });

        if (method === "POST" && u.pathname === "/v1/awaken/sessions/sesn_m1/tokens") {
          return new Response(
            JSON.stringify({
              id: "aat_m1",
              object: "client_token",
              token_type: "Bearer",
              access_token: "aat_test_tok_m1", // awaken-allow(secret): synthetic unit-test fixture
              expires_at: "2030-01-01T00:05:00Z",
              session_id: "sesn_m1",
              external_thread_id: "thr_m1",
              protocols: ["ai-sdk"],
              operations: ["thread.run", "thread.messages.read"],
              endpoints: { ai_sdk: "/v1/ai-sdk/threads/thr_m1/runs" },
            }),
            { status: 201 },
          );
        }
        if (method === "DELETE" && u.pathname === "/v1/awaken/sessions/sesn_m1/tokens/aat_m1") {
          return new Response(null, { status: 204 });
        }
        if (method === "POST" && u.pathname === "/v1/awaken/sessions/sesn_m1/suspend") {
          return new Response(
            JSON.stringify({ session_id: "sesn_m1", sandbox_state: "hibernated" }),
            { status: 200 },
          );
        }
        if (method === "GET" && u.pathname === "/v1/awaken/sessions/sesn_m1/retention") {
          return new Response(
            JSON.stringify({
              object: "awaken.session_retention",
              session_id: "sesn_m1",
              idle_suspend_after_secs: null,
              idle_archive_after_secs: null,
              archived_delete_after_secs: null,
              effective_idle_suspend_after_secs: 600,
              inherited_environment_idle_mode: "checkpoint_and_release",
              inherited_environment_idle_suspend_after_secs: 600,
            }),
            { status: 200 },
          );
        }
        if (method === "PATCH" && u.pathname === "/v1/awaken/sessions/sesn_m1/retention") {
          return new Response(
            JSON.stringify({
              object: "awaken.session_retention",
              session_id: "sesn_m1",
              idle_suspend_after_secs: body.idle_suspend_after_secs ?? null,
              idle_archive_after_secs: body.idle_archive_after_secs ?? null,
              archived_delete_after_secs: body.archived_delete_after_secs ?? null,
              effective_idle_suspend_after_secs: body.idle_suspend_after_secs ?? 600,
              inherited_environment_idle_mode: "checkpoint_and_release",
              inherited_environment_idle_suspend_after_secs: 600,
            }),
            { status: 200 },
          );
        }
        if (method === "GET" && u.pathname === "/v1/awaken/agents/agt_1/extensions") {
          return new Response(
            JSON.stringify({
              agent_id: "agt_1",
              object: "awaken.agent_extensions",
              version: 1,
              published: true,
              plugins: [],
              plugin_config: {},
              model_candidates: [],
              max_steps: null,
              context_policy: "keep_all",
              delegation_limits: {},
              recovery_policies: {},
              compaction: null,
              tool_exposure: {},
              tool_discovery: {},
              tool_patterns: [],
              tool_overrides: [],
            }),
            { status: 200 },
          );
        }
        if (method === "PATCH" && u.pathname === "/v1/awaken/agents/agt_1/extensions") {
          return new Response(
            JSON.stringify({
              agent_id: "agt_1",
              object: "awaken.agent_extensions",
              version: 2,
              published: true,
              publication_id: "pub_2",
              fingerprint: "fp_2",
              plugins: body.plugins,
              plugin_config: body.plugin_config,
              model_candidates: [],
              max_steps: body.max_steps,
              context_policy: "keep_all",
              delegation_limits: {},
              recovery_policies: {},
              compaction: null,
              tool_exposure: {},
              tool_discovery: {},
              tool_patterns: [],
              tool_overrides: [],
            }),
            { status: 200 },
          );
        }
        throw new Error(`unexpected ${method} ${u.pathname}`);
      },
    });

    const tok = await client.mintSessionToken("sesn_m1", {
      protocols: ["ai-sdk"],
      operations: ["thread.run", "thread.messages.read"],
      expiresInSeconds: 300,
      allowedOrigin: "https://app.customer.example",
    });
    assert.equal(tok.access_token, "aat_test_tok_m1");
    assert.equal(tok.session_id, "sesn_m1");
    assert.equal(calls[0].body.allowed_origin, "https://app.customer.example");

    await assert.rejects(
      () =>
        client.mintSessionToken("sesn_m1", {
          allowedOrigin: "http://app.customer.example",
        }),
      AwakenValidationError,
    );
    await assert.rejects(
      () =>
        client.mintSessionToken("sesn_m1", {
          allowedOrigin: "https://app.customer.example/path",
        }),
      AwakenValidationError,
    );

    await client.revokeSessionToken("sesn_m1", "aat_m1");

    const sus = await client.suspendSession("sesn_m1");
    assert.equal(sus.sandboxState, "hibernated");

    const ret0 = await client.getSessionRetention("sesn_m1");
    assert.equal(ret0.object, "awaken.session_retention");
    assert.equal(ret0.effective_idle_suspend_after_secs, 600);

    const ret1 = await client.patchSessionRetention("sesn_m1", {
      idle_suspend_after_secs: 120,
      idle_archive_after_secs: 3600,
    });
    assert.equal(ret1.idle_suspend_after_secs, 120);
    assert.equal(ret1.idle_archive_after_secs, 3600);
    assert.deepEqual(calls[calls.length - 1].body, {
      idle_suspend_after_secs: 120,
      idle_archive_after_secs: 3600,
    });

    const ret2 = await client.patchSessionRetention("sesn_m1", {
      idle_suspend_after_secs: null,
    });
    assert.equal(ret2.idle_suspend_after_secs, null);
    assert.deepEqual(calls[calls.length - 1].body, {
      idle_suspend_after_secs: null,
    });

    await assert.rejects(
      () => client.patchSessionRetention("sesn_m1", { idle_suspend_after_secs: 0 }),
      AwakenValidationError,
    );
    await assert.rejects(
      () =>
        client.patchSessionRetention("sesn_m1", {
          idle_suspend_after_secs: 3600,
          idle_archive_after_secs: 3600,
        }),
      AwakenValidationError,
    );

    const ext0 = await client.getAgentExtensions("agt_1");
    assert.equal(ext0.version, 1);

    const ext1 = await client.patchAgentExtensions("agt_1", {
      version: 1,
      plugins: ["state_machine"],
      plugin_config: { state_machine: { machines: [{ name: "g1" }] } },
      max_steps: 20,
    });
    assert.equal(ext1.version, 2);
    assert.deepEqual(ext1.plugins, ["state_machine"]);

    await assert.rejects(
      () => client.patchAgentExtensions("agt_1", { version: 0 }),
      AwakenValidationError,
    );
    assert.equal(calls.length, 8);
  });

  it("getAgentExtensions(?version=N) and atomic getAgentSpec/putAgentSpec", async () => {
    const seen = [];
    const mockFetch = async (url, init = {}) => {
      const parsedUrl = new URL(String(url));
      const body = init.body ? JSON.parse(String(init.body)) : undefined;
      seen.push({ method: init.method ?? "GET", path: `${parsedUrl.pathname}${parsedUrl.search}`, body });
      if (parsedUrl.pathname.endsWith("/extensions")) {
        return new Response(JSON.stringify({
          agent_id: "pr-reviewer",
          object: "awaken.agent_extensions",
          version: Number(parsedUrl.searchParams.get("version") ?? 2),
          published: true,
          plugins: [],
          plugin_config: {},
          model_candidates: [],
          max_steps: 12,
          context_policy: { kind: "keep_all" },
          delegation_limits: {},
          recovery_policies: {},
          compaction: null,
          tool_exposure: {},
          tool_discovery: {},
          tool_patterns: [],
          tool_overrides: [],
        }), { status: 200, headers: { "content-type": "application/json" } });
      }
      return new Response(JSON.stringify({
        agent_id: "pr-reviewer",
        object: "awaken.agent_spec",
        version: Number(parsedUrl.searchParams.get("version") ?? 2),
        published: true,
        changed: body?.dry_run ? true : false,
        dry_run: body?.dry_run,
        core: { name: "PR Reviewer", model: "gpt-4o" },
        extensions: { max_steps: 24 },
      }), { status: 200, headers: { "content-type": "application/json" } });
    };
    const client = createAwakenServerClient({
      baseUrl: "https://awaken.example",
      apiKey: SECRET_KEY,
      fetch: mockFetch,
    });

    const hist = await client.getAgentExtensions("pr-reviewer", { version: 1 });
    assert.equal(hist.version, 1);
    const spec = await client.getAgentSpec("pr-reviewer", { version: 1 });
    assert.equal(spec.object, "awaken.agent_spec");
    const dry = await client.putAgentSpec("pr-reviewer", {
      core: { name: "PR Reviewer", model: "gpt-4o" },
      extensions: { max_steps: 24 },
      expected_version: 1,
      dry_run: true,
    });
    assert.equal(dry.dry_run, true);
    assert.deepEqual(
      seen.map((c) => `${c.method} ${c.path}`),
      [
        "GET /v1/awaken/agents/pr-reviewer/extensions?version=1",
        "GET /v1/awaken/agents/pr-reviewer/spec?version=1",
        "PUT /v1/awaken/agents/pr-reviewer/spec",
      ],
    );
    await assert.rejects(
      () => client.getAgentExtensions("pr-reviewer", { version: 0 }),
      AwakenValidationError,
    );
    await assert.rejects(
      () => client.putAgentSpec("pr-reviewer", { core: {}, expected_version: -1 }),
      AwakenValidationError,
    );
  });

  it("DT-CANONICAL-TWO-STEP: zero-orphan preflight, Step-1 malformed refusal, Step-2 partial failure recovery, field forwarding & legacy policy fallback", async () => {
    // 1. Pre-flight validation must fail BEFORE POST /v1/sessions (0 fetch calls -> zero orphan sessions).
    let preflightCalls = 0;
    const preflightClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => {
        preflightCalls += 1;
        return new Response("{}", { status: 201 });
      },
    });
    for (const badInput of [
      { externalThreadId: "t1", createSession: { agent: "agt_1" }, expiresInSeconds: 9999 },
      { externalThreadId: "t1", createSession: { agent: "agt_1" }, allowedOrigin: "http://evil.example" },
      { externalThreadId: "t1", createSession: { agent: "agt_1" }, protocols: [] },
      { externalThreadId: "t1", createSession: { agent: "agt_1", environmentId: "   " } },
    ]) {
      await assert.rejects(() => preflightClient.issueClientToken(badInput), AwakenValidationError);
    }
    assert.equal(preflightCalls, 0);

    // 2. Malformed Step-1 response (missing session id) fails closed and never calls /tokens.
    const malformedSeen = [];
    const malformedStep1Client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url) => {
        malformedSeen.push(String(url));
        return new Response(JSON.stringify({ ok: true }), { status: 201 });
      },
    });
    await assert.rejects(
      () => malformedStep1Client.issueClientToken({ externalThreadId: "t1", createSession: { agent: "agt_1" } }),
      AwakenApiError,
    );
    assert.deepEqual(malformedSeen, ["http://127.0.0.1:8080/v1/sessions"]);

    // 3. Step-1 succeeds (201), Step-2 (/tokens) fails (503) inside createClientTokenHandler:
    //    must return 502 without leaking SECRET_KEY, skip onSessionCreated, and clear inFlight for retry.
    let tokenMintAttempts = 0;
    const createdEvents = [];
    const step2FailHandler = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url) => {
        if (String(url).endsWith("/v1/sessions")) {
          return new Response(JSON.stringify({ id: "sesn_step2_test", type: "session" }), {
            status: 201,
          });
        }
        tokenMintAttempts += 1;
        if (tokenMintAttempts === 1) {
          return new Response(
            JSON.stringify({ status: 503, detail: `token backend down ${SECRET_KEY}` }),
            { status: 503 },
          );
        }
        return new Response(JSON.stringify(mockTokenPayload({ session_id: "sesn_step2_test" })), {
          status: 201,
        });
      },
      authorize: () => ({ createSession: { agent: "agt_1" }, idempotencyKey: "k_step2" }),
      onSessionCreated: (ev) => {
        createdEvents.push(ev.sessionId);
      },
    });
    const failedResp = await step2FailHandler(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_s2" }),
      }),
    );
    assert.equal(failedResp.status, 502);
    const failText = await failedResp.text();
    assert(!failText.includes(SECRET_KEY));
    assert.deepEqual(createdEvents, []);

    const retryResp = await step2FailHandler(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_s2" }),
      }),
    );
    assert.equal(retryResp.status, 200);
    assert.deepEqual(createdEvents, ["sesn_step2_test"]);

    // 4. Full field forwarding (environmentId, title, metadata, resources, vaultIds) + legacy policy fallback.
    const forwarded = [];
    const forwardClient = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url, init) => {
        forwarded.push({
          url: String(url),
          headers: Object.fromEntries(new Headers(init?.headers).entries()),
          body: init?.body ? JSON.parse(String(init.body)) : undefined,
        });
        if (String(url).endsWith("/v1/sessions")) {
          return new Response(JSON.stringify({ id: "sesn_fwd", type: "session" }), { status: 201 });
        }
        if (String(url).endsWith("/v1/awaken/client-sessions")) {
          return new Response(
            JSON.stringify({ id: "sesn_pol", client_token: mockTokenPayload({ session_id: "sesn_pol" }) }),
            { status: 201 },
          );
        }
        return new Response(JSON.stringify(mockTokenPayload({ session_id: "sesn_fwd" })), { status: 201 });
      },
    });
    await forwardClient.issueClientToken({
      externalThreadId: "chat_fwd",
      operations: ["thread.run", "thread.messages.read", "thread.attachments.upload"],
      createSession: {
        agent: "agt_fwd",
        environmentId: "env_prod",
        title: "Production run",
        metadata: { ticket: "T-42" },
        resources: [{ type: "file", file_id: "file_1" }],
        vaultIds: ["vlt_1"],
      },
    });
    assert.equal(forwarded[0].url, "http://127.0.0.1:8080/v1/sessions");
    assert.deepEqual(forwarded[0].body, {
      agent: "agt_fwd",
      environment_id: "env_prod",
      title: "Production run",
      metadata: { ticket: "T-42" },
      resources: [{ type: "file", file_id: "file_1" }],
      vault_ids: ["vlt_1"],
    });
    assert.deepEqual(forwarded[1].body, {
      external_thread_id: "chat_fwd",
      operations: ["thread.run", "thread.messages.read", "thread.attachments.upload"],
    });

    const policyFallback = await forwardClient.issueClientToken({
      externalThreadId: "chat_pol",
      createSession: { agent: "agt_fwd", policy: { max_cost: 5 } },
    });
    assert.equal(policyFallback.session_id, "sesn_pol");
    assert.equal(forwarded[2].url, "http://127.0.0.1:8080/v1/awaken/client-sessions");
  });

  it("getSessionPermission / patchSessionPermission and createClientTokenHandler fail-closed sessionPermission", async () => {
    const calls = [];
    const client = createAwakenServerClient({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url, init) => {
        const u = new URL(String(url));
        const method = init?.method ?? "GET";
        const body = init?.body ? JSON.parse(String(init.body)) : undefined;
        calls.push({ method, path: u.pathname, body });

        if (method === "GET" && u.pathname === "/v1/awaken/sessions/sesn_p1/permission") {
          return new Response(
            JSON.stringify({
              object: "awaken.session_permission",
              session_id: "sesn_p1",
              revision: 2,
              mode: "observing_only",
              on_error: "deny",
              guidance: "Stay inside docs/",
              checks: [
                {
                  id: "no_env",
                  match_tools: ["read"],
                  match_args: [{ key: "path", contains: ".env" }],
                  effect: "deny",
                },
              ],
            }),
            { status: 200 },
          );
        }
        if (method === "PATCH" && u.pathname === "/v1/awaken/sessions/sesn_p1/permission") {
          return new Response(
            JSON.stringify({
              object: "awaken.session_permission",
              session_id: "sesn_p1",
              revision: 3,
              ...body,
              checks: body.checks ?? [],
            }),
            { status: 200 },
          );
        }
        throw new Error(`unexpected ${method} ${u.pathname}`);
      },
    });

    const cur = await client.getSessionPermission("sesn_p1");
    assert.equal(cur.object, "awaken.session_permission");
    assert.equal(cur.mode, "observing_only");
    assert.equal(cur.checks.length, 1);

    const updated = await client.patchSessionPermission("sesn_p1", {
      mode: "observing_only",
      on_error: "deny",
      guidance: "Never run deploys",
      checks: [
        {
          id: "block_rm",
          match_tools: ["bash"],
          match_args: [{ key: "command", contains: "rm -rf" }],
          effect: "deny",
          scope: "all_allowed",
        },
      ],
    });
    assert.equal(updated.revision, 3);
    assert.equal(updated.on_error, "deny");
    assert.equal(updated.checks[0].id, "block_rm");

    // Client-side validation rejects invalid check (missing both prompt and match_args) and invalid mode
    await assert.rejects(
      () =>
        client.patchSessionPermission("sesn_p1", {
          checks: [{ id: "empty_rule", effect: "deny" }],
        }),
      AwakenValidationError,
    );
    await assert.rejects(
      () =>
        client.patchSessionPermission("sesn_p1", {
          mode: "always_allow",
        }),
      AwakenValidationError,
    );

    // createClientTokenHandler applies sessionPermission fail-closed BEFORE returning token
    const order = [];
    let failPatch = false;
    const handler = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async (url, init) => {
        const u = new URL(String(url));
        const method = init?.method ?? "GET";
        order.push(`${method} ${u.pathname}`);
        if (method === "POST" && u.pathname === "/v1/sessions") {
          return new Response(JSON.stringify({ id: "sesn_hperm", type: "session" }), {
            status: 201,
          });
        }
        if (method === "POST" && u.pathname === "/v1/awaken/sessions/sesn_hperm/tokens") {
          return new Response(
            JSON.stringify(mockTokenPayload({ session_id: "sesn_hperm" })),
            { status: 201 },
          );
        }
        if (method === "PATCH" && u.pathname === "/v1/awaken/sessions/sesn_hperm/permission") {
          if (failPatch) {
            return new Response(
              JSON.stringify({ status: 422, detail: "mode not allowlisted" }),
              { status: 422 },
            );
          }
          return new Response(
            JSON.stringify({
              object: "awaken.session_permission",
              session_id: "sesn_hperm",
              revision: 2,
              checks: [],
            }),
            { status: 200 },
          );
        }
        throw new Error(`unexpected ${method} ${u.pathname}`);
      },
      authorize: () => ({
        createSession: { agent: "agt_1" },
        sessionPermission: {
          mode: "observing_only",
          checks: [
            {
              id: "no_prod",
              match_tools: ["bash"],
              match_args: [{ key: "command", contains: "prod" }],
              effect: "deny",
            },
          ],
        },
      }),
    });

    const okResp = await handler(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "thr_perm_1" }),
      }),
    );
    assert.equal(okResp.status, 200);
    assert.deepEqual(order, [
      "POST /v1/sessions",
      "POST /v1/awaken/sessions/sesn_hperm/tokens",
      "PATCH /v1/awaken/sessions/sesn_hperm/permission",
    ]);

    // When PATCH /permission fails with 422, handler must fail closed with 422 and NOT hand out token!
    failPatch = true;
    const failResp = await handler(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "thr_perm_2" }),
      }),
    );
    assert.equal(failResp.status, 422);
    const failBody = await failResp.json();
    assert.equal("access_token" in failBody, false);
  });
});
