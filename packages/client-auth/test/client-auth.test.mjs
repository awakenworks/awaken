import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { createClientTokenProvider } from "../dist/index.js";

function makeGrant(token, expiresAtMs, overrides = {}) {
  return {
    access_token: token,
    expires_at: new Date(expiresAtMs).toISOString(),
    external_thread_id: "chat/42",
    protocols: ["ai-sdk", "ag-ui"],
    operations: ["thread.run", "thread.messages.read"],
    endpoints: {
      ai_sdk: "/v1/ai-sdk/threads/chat%2F42/runs",
      ag_ui: "/v1/ag-ui",
    },
    ...overrides,
  };
}

describe("DT-RENEW: single-flight, proactive silent renewal, and bounded 401 retry", () => {
  it("R1/R2/R3: coalesces concurrent cold fetches, serves cache, and renews proactively before expiry", async () => {
    let clockMs = Date.parse("2030-01-01T00:00:00Z");
    let tokenCalls = 0;

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/awaken/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      idempotencyKey: "init-42",
      refreshBufferMs: 60_000,
      now: () => clockMs,
      fetch: async (url, init) => {
        assert.equal(String(url), "https://app.test/api/awaken/token");
        assert.equal(init?.credentials, "same-origin");
        assert.equal(init?.redirect, "error");
        tokenCalls += 1;
        // Idempotency-Key sent only on initial fetch
        const idem = new Headers(init?.headers).get("idempotency-key");
        if (tokenCalls === 1) assert.equal(idem, "init-42");
        else assert.equal(idem, null);
        await new Promise((r) => setTimeout(r, 15));
        return new Response(
          JSON.stringify(makeGrant(`tok_${tokenCalls}`, clockMs + 300_000)),
          { status: 200 },
        );
      },
    });

    // R1: 5 concurrent calls share 1 fetch
    const grants = await Promise.all(Array.from({ length: 5 }, () => provider.getGrant()));
    assert.equal(tokenCalls, 1);
    assert(grants.every((g) => g.access_token === "tok_1"));

    // R2: 200s elapsed (100s remaining > 60s buffer) -> cache hit
    clockMs += 200_000;
    const cachedHeaders = await provider.headers();
    assert.deepEqual(cachedHeaders, { Authorization: "Bearer tok_1" });
    assert.equal(tokenCalls, 1);

    // R3: 245s elapsed (55s remaining <= 60s buffer) -> proactive silent renewal
    clockMs += 45_000;
    const freshHeaders = await provider.headers();
    assert.deepEqual(freshHeaders, { Authorization: "Bearer tok_2" });
    assert.equal(tokenCalls, 2);
  });

  it("R4/R5: retries once on 401 after refreshing token, stops on repeated 401, and never retries non-401", async () => {
    let clockMs = Date.parse("2030-01-01T00:00:00Z");
    let tokenCalls = 0;
    let dataCalls = 0;
    let mode = "recover-on-second";

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/awaken/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url, init) => {
        if (String(url) === "https://app.test/api/awaken/token") {
          tokenCalls += 1;
          return new Response(
            JSON.stringify(makeGrant(`tok_${tokenCalls}`, clockMs + 300_000)),
            { status: 200 },
          );
        }
        dataCalls += 1;
        const auth = new Headers(init?.headers).get("authorization");
        if (mode === "recover-on-second") {
          return auth === "Bearer tok_1"
            ? new Response("expired", { status: 401 })
            : new Response(JSON.stringify({ ok: true }), { status: 200 });
        }
        if (mode === "always-401") {
          return new Response("still-unauthorized", { status: 401 });
        }
        return new Response("conflict", { status: 409 });
      },
    });

    const aiSdkUrl = await provider.aiSdkUrl();
    assert.equal(aiSdkUrl, "https://awaken.test/v1/ai-sdk/threads/chat%2F42/runs");

    // R4a: 401 -> refresh -> replay succeeds
    const rOk = await provider.authorizedFetch(aiSdkUrl, { method: "POST", body: "{}" });
    assert.equal(rOk.status, 200);
    assert.equal(tokenCalls, 2);
    assert.equal(dataCalls, 2);

    // R4b: repeated 401 stops after exactly 1 retry (no infinite loop)
    mode = "always-401";
    dataCalls = 0;
    const r401 = await provider.authorizedFetch(aiSdkUrl, { method: "POST", body: "{}" });
    assert.equal(r401.status, 401);
    assert.equal(dataCalls, 2);

    // R5: 409 does not trigger refresh or retry
    mode = "conflict";
    dataCalls = 0;
    const beforeRefreshCount = tokenCalls;
    const r409 = await provider.authorizedFetch(aiSdkUrl, { method: "POST", body: "{}" });
    assert.equal(r409.status, 409);
    assert.equal(dataCalls, 1);
    assert.equal(tokenCalls, beforeRefreshCount);
  });

  it("R6: rejects silent external_thread_id swap or already-expired token", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    const swapped = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async () =>
        new Response(
          JSON.stringify(makeGrant("tok_1", clockMs + 300_000, { external_thread_id: "other" })),
          { status: 200 },
        ),
    });
    await assert.rejects(() => swapped.getGrant(), /thread binding changed/);

    const expired = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async () =>
        new Response(JSON.stringify(makeGrant("tok_1", clockMs - 1_000)), { status: 200 }),
    });
    await assert.rejects(() => expired.getGrant(), /already expired/);
  });
});

describe("DT-CONFINEMENT: allowlist-only destination guard", () => {
  it("C1..C5: sends token only to granted frontend endpoints and blocks all backend APIs, foreign threads, and foreign origins", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    const sent = [];

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url, init) => {
        if (String(url) === "https://app.test/api/token") {
          return new Response(
            JSON.stringify(
              makeGrant("tok_confined", clockMs + 300_000, {
                protocols: ["ai-sdk"],
                endpoints: { ai_sdk: "/v1/ai-sdk/threads/chat%2F42/runs" },
              }),
            ),
            { status: 200 },
          );
        }
        sent.push({
          url: String(url),
          credentials: init?.credentials,
          redirect: init?.redirect,
          auth: new Headers(init?.headers).get("authorization"),
        });
        return new Response("{}", { status: 200 });
      },
    });

    // C1: allowed ai-sdk runs + messages + stream
    await provider.authorizedFetch("https://awaken.test/v1/ai-sdk/threads/chat%2F42/runs", { method: "POST" });
    await provider.authorizedFetch("https://awaken.test/v1/ai-sdk/threads/chat%2F42/messages");
    await provider.authorizedFetch("https://awaken.test/v1/ai-sdk/threads/chat%2F42/stream?after=m1");
    assert.equal(sent.length, 3);
    for (const req of sent) {
      assert.equal(req.auth, "Bearer tok_confined");
      assert.equal(req.credentials, "omit");
      assert.equal(req.redirect, "error");
    }

    // C2..C6: forbidden destinations (including path traversal) must fail BEFORE fetch
    const forbidden = [
      "https://evil.example/v1/ai-sdk/threads/chat%2F42/runs",
      "https://awaken.test/v1/sessions",
      "https://awaken.test/v1/awaken/sessions/sesn_1/sandbox/suspend",
      "https://awaken.test/v1/awaken/client-tokens",
      "https://awaken.test/v1/config/credentials",
      "https://awaken.test/v1/ai-sdk/threads/other-thread/runs",
      "https://awaken.test/v1/ai-sdk/threads/chat%2F42/../../../sessions",
      "https://awaken.test/v1/ag-ui", // not granted in this token
    ];
    for (const badUrl of forbidden) {
      await assert.rejects(
        () => provider.authorizedFetch(badUrl, { method: "POST" }),
        /unauthorized destination/,
      );
    }
    await assert.rejects(() => provider.agUiUrl(), /does not grant ag-ui/);
    assert.equal(sent.length, 3, "no forbidden request may ever touch fetch");

    // Same-origin proxy basePath confinement (`/awaken`)
    const proxySent = [];
    const proxyProvider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://app.test/awaken",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url) => {
        if (String(url) === "https://app.test/api/token") {
          return new Response(JSON.stringify(makeGrant("tok_proxy", clockMs + 300_000)), { status: 200 });
        }
        proxySent.push(String(url));
        return new Response("{}", { status: 200 });
      },
    });
    assert.equal(
      await proxyProvider.aiSdkUrl(),
      "https://app.test/awaken/v1/ai-sdk/threads/chat%2F42/runs",
    );
    await proxyProvider.authorizedFetch("https://app.test/awaken/v1/ag-ui", { method: "POST" });
    await assert.rejects(
      () => proxyProvider.authorizedFetch("https://app.test/awaken/v1/sessions", { method: "POST" }),
      /unauthorized destination/,
    );
    assert.deepEqual(proxySent, ["https://app.test/awaken/v1/ag-ui"]);
  });

  it("AG-UI & AI SDK options, readMessages, and stop use auto-renewing confined fetch", async () => {
    let clockMs = Date.parse("2030-01-01T00:00:00Z");
    let tokenCalls = 0;
    const seen = [];

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url, init) => {
        const href = String(url);
        if (href === "https://app.test/api/token") {
          tokenCalls += 1;
          return new Response(JSON.stringify(makeGrant(`tok_${tokenCalls}`, clockMs + 300_000)), {
            status: 200,
          });
        }
        seen.push({
          href,
          method: init?.method ?? "GET",
          auth: new Headers(init?.headers).get("authorization"),
        });
        if (href.endsWith("/messages")) {
          return new Response(JSON.stringify({ items: [{ id: "m1", role: "assistant" }] }), {
            status: 200,
          });
        }
        if (init?.method === "DELETE") {
          return new Response(JSON.stringify({ id: "run_1", thread_id: "sesn_1" }), {
            status: 202,
          });
        }
        return new Response("{}", { status: 200 });
      },
    });

    const agUiOpts = await provider.agUiAgentOptions();
    assert.equal(agUiOpts.url, "https://awaken.test/v1/ag-ui");
    assert.equal(agUiOpts.threadId, "chat/42");
    const aiSdkOpts = await provider.aiSdkTransportOptions();
    assert.equal(aiSdkOpts.api, "https://awaken.test/v1/ai-sdk/threads/chat%2F42/runs");

    // Advance clock past 15m TTL: AG-UI's injected fetch silently renews before posting!
    clockMs += 260_000;
    const res = await agUiOpts.fetch(agUiOpts.url, { method: "POST", body: "{}" });
    assert.equal(res.status, 200);
    assert.equal(tokenCalls, 2);
    assert.equal(seen[0].auth, "Bearer tok_2");

    const items = await provider.readMessages("ag-ui");
    assert.equal(items.length, 1);
    const receipt = await provider.stop("ag-ui");
    assert.deepEqual(receipt, { id: "run_1", thread_id: "sesn_1" });
    assert.deepEqual(
      seen.map((s) => `${s.method} ${s.href}`),
      [
        "POST https://awaken.test/v1/ag-ui",
        "GET https://awaken.test/v1/ag-ui/threads/chat%2F42/messages",
        "DELETE https://awaken.test/v1/ag-ui/threads/chat%2F42/runs",
      ],
    );
  });

  it("R7/R8/R9/S1/M1: recovers from BFF outage, isolates single-flight aborts, handles non-replayable stream 401, and rejects invalid stop/history", async () => {
    let clockMs = 1_700_000_000_000;
    let bffCalls = 0;
    let failBff = true;
    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat_err",
      now: () => clockMs,
      fetch: async (url) => {
        const href = String(url);
        if (href === "https://app.test/api/token") {
          bffCalls += 1;
          await new Promise((r) => setTimeout(r, 15));
          if (failBff) return new Response("unavailable", { status: 503 });
          return new Response(
            JSON.stringify(makeGrant(`tok_${bffCalls}`, clockMs + 300_000, { external_thread_id: "chat_err", endpoints: { ai_sdk: "/v1/ai-sdk/threads/chat_err/runs", ag_ui: "/v1/ag-ui" } })),
            { status: 200 },
          );
        }
        return new Response("{}", { status: 200 });
      },
    });

    // R7: BFF 503 rejects cleanly, clears inFlight, and next attempt succeeds once BFF recovers.
    await assert.rejects(() => provider.getGrant(), /HTTP 503/);
    failBff = false;

    // R8: Caller A & Caller B coalesce on cold fetch; Caller A aborts mid-flight -> A rejects, B resolves!
    const acA = new AbortController();
    const pA = provider.getGrant({ signal: acA.signal });
    const pB = provider.getGrant();
    setTimeout(() => acA.abort(new Error("caller-a-aborted")), 4);
    await assert.rejects(() => pA, /caller-a-aborted/);
    const grantB = await pB;
    assert.equal(grantB.access_token, "tok_2");
    assert.equal(bffCalls, 2);

    // R9: ReadableStream body hitting 401 invalidates stale cache and returns 401 cleanly (no Body unusable crash).
    let streamBffCalls = 0;
    let first401 = true;
    const streamProvider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat_s",
      now: () => clockMs,
      fetch: async (url, init) => {
        const href = String(url);
        if (href === "https://app.test/api/token") {
          streamBffCalls += 1;
          return new Response(
            JSON.stringify(makeGrant(`stok_${streamBffCalls}`, clockMs + 300_000, { external_thread_id: "chat_s", endpoints: { ai_sdk: "/v1/ai-sdk/threads/chat_s/runs", ag_ui: "/v1/ag-ui" } })),
            { status: 200 },
          );
        }
        if (first401) {
          first401 = false;
          return new Response("expired", { status: 401 });
        }
        return new Response(JSON.stringify({ auth: new Headers(init?.headers).get("authorization") }), { status: 200 });
      },
    });
    const streamBody = new ReadableStream({
      start(controller) {
        controller.enqueue(new TextEncoder().encode("{}"));
        controller.close();
      },
    });
    const streamRes = await streamProvider.authorizedFetch(
      "https://awaken.test/v1/ai-sdk/threads/chat_s/runs",
      { method: "POST", body: streamBody, duplex: "half" },
    );
    assert.equal(streamRes.status, 401);
    assert.equal(streamBffCalls, 1);
    // Next normal request automatically fetches a fresh token because stale cache was invalidated.
    const nextRes = await streamProvider.authorizedFetch(
      "https://awaken.test/v1/ai-sdk/threads/chat_s/runs",
      { method: "POST", body: "{}" },
    );
    assert.equal(nextRes.status, 200);
    assert.equal((await nextRes.json()).auth, "Bearer stok_2");
    assert.equal(streamBffCalls, 2);

    // S1/S2 & M1: stop() rejects non-202 and invalid receipts; readMessages() rejects non-2xx and malformed JSON.
    let stopMode = "status-503";
    let historyMode = "status-503";
    const errProvider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat_m",
      now: () => clockMs,
      fetch: async (url, init) => {
        const href = String(url);
        if (href === "https://app.test/api/token") {
          return new Response(
            JSON.stringify(makeGrant("mtok_1", clockMs + 300_000, { external_thread_id: "chat_m", endpoints: { ai_sdk: "/v1/ai-sdk/threads/chat_m/runs", ag_ui: "/v1/ag-ui" } })),
            { status: 200 },
          );
        }
        if (init?.method === "DELETE") {
          if (stopMode === "status-503") return new Response("busy", { status: 503 });
          return new Response(JSON.stringify({ id: "   ", thread_id: "sesn_1" }), { status: 202 });
        }
        if (historyMode === "status-503") return new Response("down", { status: 503 });
        return new Response(JSON.stringify({ not_items: [] }), { status: 200 });
      },
    });
    await assert.rejects(() => errProvider.stop("ai-sdk"), /Stop refused \(HTTP 503\)/);
    stopMode = "bad-receipt";
    await assert.rejects(() => errProvider.stop("ai-sdk"), /no durable receipt/);
    await assert.rejects(() => errProvider.readMessages("ai-sdk"), /History unavailable \(HTTP 503\)/);
    historyMode = "malformed";
    await assert.rejects(() => errProvider.readMessages("ai-sdk"), /did not contain items/);
  });

  it("public hosted data-plane: accepts matching absolute endpoints and refuses foreign-origin endpoint tampering", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    const calls = [];
    const hostedProvider = createClientTokenProvider({
      tokenEndpoint: "https://app.customer.example/api/token",
      awakenBaseUrl: "https://client.awaken.example",
      externalThreadId: "thr_hosted",
      now: () => clockMs,
      fetch: async (url, init) => {
        const href = String(url);
        calls.push({ href, method: init?.method ?? "GET" });
        if (href === "https://app.customer.example/api/token") {
          return new Response(
            JSON.stringify(
              makeGrant("tok_hosted", clockMs + 300_000, {
                external_thread_id: "thr_hosted",
                endpoints: {
                  ai_sdk: "https://client.awaken.example/v1/ai-sdk/threads/thr_hosted/runs",
                  ag_ui: "https://client.awaken.example/v1/ag-ui",
                },
              }),
            ),
            { status: 200 },
          );
        }
        if (init?.method === "DELETE") {
          return new Response(JSON.stringify({ id: "run_1", thread_id: "thr_hosted" }), { status: 202 });
        }
        return new Response(JSON.stringify({ items: [{ id: "m1" }] }), { status: 200 });
      },
    });

    const opts = await hostedProvider.aiSdkTransportOptions();
    assert.equal(opts.api, "https://client.awaken.example/v1/ai-sdk/threads/thr_hosted/runs");
    const agOpts = await hostedProvider.agUiAgentOptions();
    assert.equal(agOpts.url, "https://client.awaken.example/v1/ag-ui");
    const msgs = await hostedProvider.readMessages("ai-sdk");
    assert.equal(msgs.length, 1);
    const stopReceipt = await hostedProvider.stop("ag-ui");
    assert.equal(stopReceipt.id, "run_1");

    // Native AI SDK zero-glue endpoints (/v1/ai-sdk/chat and /v1/ai-sdk/chat/:tid/stream)
    // are allowed for the bound thread, while foreign thread stream is blocked before fetch!
    const chatRes = await hostedProvider.authorizedFetch("https://client.awaken.example/v1/ai-sdk/chat", {
      method: "POST",
      body: JSON.stringify({ id: "thr_hosted", messages: [] }),
    });
    assert.equal(chatRes.status, 200);
    const streamRes = await hostedProvider.authorizedFetch(
      "https://client.awaken.example/v1/ai-sdk/chat/thr_hosted/stream",
      { method: "GET" },
    );
    assert.equal(streamRes.status, 200);
    await assert.rejects(
      () =>
        hostedProvider.authorizedFetch(
          "https://client.awaken.example/v1/ai-sdk/chat/foreign_thr/stream",
          { method: "GET" },
        ),
      /unauthorized destination/i,
    );

    // Flat multi-agent sub-thread discovery (/children) and sthr_* read/stream/stop
    // are allowed under the same session token, while POST to sthr_* stays blocked!
    const childrenRes = await hostedProvider.authorizedFetch(
      "https://client.awaken.example/v1/ai-sdk/threads/thr_hosted/children",
      { method: "GET" },
    );
    assert.equal(childrenRes.status, 200);
    const childMsgRes = await hostedProvider.authorizedFetch(
      "https://client.awaken.example/v1/ai-sdk/threads/sthr_sub_1/messages",
      { method: "GET" },
    );
    assert.equal(childMsgRes.status, 200);
    const childStopRes = await hostedProvider.authorizedFetch(
      "https://client.awaken.example/v1/ai-sdk/threads/sthr_sub_1/runs",
      { method: "DELETE" },
    );
    assert.equal(childStopRes.status, 202);
    await assert.rejects(
      () =>
        hostedProvider.authorizedFetch(
          "https://client.awaken.example/v1/ai-sdk/threads/sthr_sub_1/runs",
          { method: "POST", body: "{}" },
        ),
      /unauthorized destination/i,
    );

    // Tampered foreign-origin endpoint in token payload must fail closed before sending any token!
    const evilProvider = createClientTokenProvider({
      tokenEndpoint: "https://app.customer.example/api/token",
      awakenBaseUrl: "https://client.awaken.example",
      externalThreadId: "thr_hosted",
      now: () => clockMs,
      fetch: async () =>
        new Response(
          JSON.stringify(
            makeGrant("tok_evil", clockMs + 300_000, {
              external_thread_id: "thr_hosted",
              endpoints: {
                ai_sdk: "https://evil.attacker.example/v1/ai-sdk/threads/thr_hosted/runs",
              },
            }),
          ),
          { status: 200 },
        ),
    });
    await assert.rejects(() => evilProvider.getGrant(), /origin mismatch/i);
  });

  it("single-flight tokenTimeoutMs clears hung inFlight so subsequent callers recover cleanly", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let attempts = 0;
    const provider = createClientTokenProvider({
      tokenEndpoint: "/api/awaken/token",
      awakenBaseUrl: "http://127.0.0.1:8080",
      externalThreadId: "thr_timeout",
      tokenTimeoutMs: 25,
      now: () => clockMs,
      fetch: async (_url, init) => {
        attempts += 1;
        if (attempts === 1) {
          return new Promise((_resolve, reject) => {
            const openSocket = setTimeout(() => reject(new Error("should-have-timed-out")), 5000);
            init?.signal?.addEventListener(
              "abort",
              () => {
                clearTimeout(openSocket);
                reject(init.signal.reason);
              },
              { once: true },
            );
          });
        }
        return new Response(
          JSON.stringify(
            makeGrant("tok_recovered", clockMs + 300_000, {
              external_thread_id: "thr_timeout",
            }),
          ),
          { status: 200 },
        );
      },
    });

    await assert.rejects(
      () => provider.getGrant(),
      (err) => err?.name === "TimeoutError" || err?.name === "AbortError",
    );
    const recovered = await provider.getGrant();
    assert.equal(recovered.access_token, "tok_recovered");
    assert.equal(attempts, 2);
  });
});
