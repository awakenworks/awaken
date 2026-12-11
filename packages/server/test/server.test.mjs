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

  it("T4/T5: sends exact wire payload for createSession (no environment_id) and sessionId attach", async () => {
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
        return new Response(JSON.stringify(mockTokenPayload()), { status: 201 });
      },
    });

    const created = await client.issueClientToken({
      externalThreadId: "chat_1",
      createSession: { agent: { id: "agt_support", version: 3 }, title: "Help" },
      idempotencyKey: "user1:chat_1:init",
    });
    assert.equal(created.session_id, "sesn_created_1");
    assert.equal(seen[0].url, "http://127.0.0.1:8080/v1/awaken/client-tokens");
    assert.equal(seen[0].method, "POST");
    assert.equal(seen[0].redirect, "error");
    assert.equal(seen[0].headers["authorization"], `Bearer ${SECRET_KEY}`);
    assert.equal(seen[0].headers["anthropic-workspace-id"], "ws_prod");
    assert.equal(seen[0].headers["idempotency-key"], "user1:chat_1:init");
    assert.deepEqual(seen[0].body, {
      external_thread_id: "chat_1",
      create_session: { agent: { id: "agt_support", version: 3 }, title: "Help" },
    });

    await client.issueClientToken({
      externalThreadId: "chat_1",
      sessionId: "sesn_existing",
      protocols: ["ai-sdk"],
      expiresInSeconds: 600,
    });
    assert.deepEqual(seen[1].body, {
      external_thread_id: "chat_1",
      session_id: "sesn_existing",
      protocols: ["ai-sdk"],
      expires_in_seconds: 600,
    });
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
    let upstreamCalls = 0;
    const createdEvents = [];
    const handler = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => {
        upstreamCalls += 1;
        await new Promise((r) => setTimeout(r, 25));
        return new Response(
          JSON.stringify(mockTokenPayload({ session_id: `sesn_${upstreamCalls}` })),
          { status: 201 },
        );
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

    // H5/H6: two concurrent identical create calls with same user+idempotencyKey coalesce into 1 upstream call
    upstreamCalls = 0;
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
    assert.equal(upstreamCalls, 1);
    assert.deepEqual(createdEvents, ["sesn_1"]);

    // Distinct callers with no idempotencyKey never share a flight
    upstreamCalls = 0;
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
    assert.equal(upstreamCalls, 2);
  });

  it("H7/H8: hides internal DB errors and upstream secret details on failure", async () => {
    const dbFailHandler = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => new Response(JSON.stringify(mockTokenPayload()), { status: 201 }),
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

  it("H9: coalesced failure clears inFlight for retry and isolates caller abort from siblings", async () => {
    let attempt = 0;
    const failThenRecover = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => {
        attempt += 1;
        await new Promise((r) => setTimeout(r, 15));
        if (attempt === 1) {
          return new Response(JSON.stringify({ status: 503, detail: "transient" }), { status: 503 });
        }
        return new Response(JSON.stringify(mockTokenPayload()), { status: 201 });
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
    assert.equal(attempt, 1);
    const recovered = await failThenRecover(
      new Request("https://app.test/api/token", {
        method: "POST",
        body: JSON.stringify({ external_thread_id: "chat_retry" }),
      }),
    );
    assert.equal(recovered.status, 200);
    assert.equal(attempt, 2);

    // Caller 1 aborts mid-flight; coalesced Caller 2 must still succeed!
    let sharedCalls = 0;
    const abortIsolated = createClientTokenHandler({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: SECRET_KEY,
      fetch: async () => {
        sharedCalls += 1;
        await new Promise((r) => setTimeout(r, 25));
        return new Response(JSON.stringify(mockTokenPayload()), { status: 201 });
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
    assert.doesNotMatch(code, /\/v1\/awaken\/client-tokens/);
    assert.throws(() => new Function(code)(), /trusted backend/i);
  });
});
