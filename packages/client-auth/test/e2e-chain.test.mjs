import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { createClientTokenProvider } from "../dist/index.js";
import { createClientTokenHandler } from "../../server/dist/index.js";

describe("DT-E2E-CHAIN: browser @awaken/client-auth -> BFF @awaken/server -> Awaken", () => {
  it("creates session once, persists mapping, renews silently via session_id, and recovers from 401", async () => {
    let clockMs = Date.parse("2030-01-01T00:00:00Z");
    const db = new Map(); // userId:threadId -> sessionId
    const awakenCalls = [];
    let tokenSeq = 0;
    let activeToken = "";

    const serverKey = "fixture-server-key"; // awaken-allow(secret): synthetic unit-test fixture

    // Simulated Awaken Coordinator endpoints
    const awakenFetch = async (url, init) => {
      const parsed = new URL(String(url));
      const auth = new Headers(init?.headers).get("authorization");
      if (parsed.pathname === "/v1/awaken/client-tokens") {
        assert.equal(auth, `Bearer ${serverKey}`);
        const body = JSON.parse(String(init?.body));
        awakenCalls.push(body);
        tokenSeq += 1;
        activeToken = `awaken_aat_${tokenSeq}`;
        const sessionId = body.session_id ?? `sesn_new_${tokenSeq}`;
        return new Response(
          JSON.stringify({
            id: `aat_${tokenSeq}`,
            object: "client_token",
            token_type: "Bearer",
            access_token: activeToken,
            expires_at: new Date(clockMs + 300_000).toISOString(),
            session_id: sessionId,
            external_thread_id: body.external_thread_id,
            protocols: ["ai-sdk", "ag-ui"],
            operations: ["thread.run", "thread.messages.read"],
            endpoints: {
              ai_sdk: `/v1/ai-sdk/threads/${encodeURIComponent(body.external_thread_id)}/runs`,
              ag_ui: "/v1/ag-ui",
            },
          }),
          { status: 201, headers: { "cache-control": "no-store" } },
        );
      }
      if (parsed.pathname === "/v1/ai-sdk/threads/chat_e2e/runs") {
        if (auth !== `Bearer ${activeToken}`) {
          return new Response("expired", { status: 401 });
        }
        return new Response(JSON.stringify({ streamed: true }), { status: 200 });
      }
      return new Response("forbidden", { status: 403 });
    };

    // Real @awaken/server BFF handler
    const bffHandler = createClientTokenHandler({
      baseUrl: "https://awaken.test",
      apiKey: serverKey,
      fetch: awakenFetch,
      authorize: (_req, { externalThreadId }) => {
        const existing = db.get(`alice:${externalThreadId}`);
        return existing
          ? { sessionId: existing }
          : {
              createSession: { agent: "agt_support" },
              idempotencyKey: `alice:${externalThreadId}:init`,
            };
      },
      onSessionCreated: ({ externalThreadId, sessionId }) => {
        db.set(`alice:${externalThreadId}`, sessionId);
      },
    });

    // Browser fetch routes /api/awaken/token -> BFF, and https://awaken.test/* -> Awaken
    const browserFetch = async (input, init) => {
      const url = input instanceof Request ? input.url : String(input);
      if (url === "https://app.test/api/awaken/token") {
        return bffHandler(new Request(url, init));
      }
      return awakenFetch(input, init);
    };

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/awaken/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat_e2e",
      now: () => clockMs,
      fetch: browserFetch,
    });

    // Turn 1: cold start creates Session via BFF + stores mapping in DB
    const runUrl = await provider.aiSdkUrl();
    assert.equal(runUrl, "https://awaken.test/v1/ai-sdk/threads/chat_e2e/runs");
    assert.equal(db.get("alice:chat_e2e"), "sesn_new_1");
    assert.equal("create_session" in awakenCalls[0], true);

    const turn1 = await provider.authorizedFetch(runUrl, { method: "POST", body: "{}" });
    assert.equal(turn1.status, 200);

    // Turn 2: advance clock past refresh buffer -> silently renews using saved session_id (no new Session!)
    clockMs += 250_000;
    const turn2 = await provider.authorizedFetch(runUrl, { method: "POST", body: "{}" });
    assert.equal(turn2.status, 200);
    assert.equal(awakenCalls.length, 2);
    assert.equal(awakenCalls[1].session_id, "sesn_new_1");
    assert.equal("create_session" in awakenCalls[1], false);

    // Turn 3: simulate server-side revocation (activeToken invalidated) -> 401 -> single refresh -> succeeds
    activeToken = "revoked-fixture"; // awaken-allow(secret): synthetic unit-test fixture
    const turn3 = await provider.authorizedFetch(runUrl, { method: "POST", body: "{}" });
    assert.equal(turn3.status, 200);
    assert.equal(awakenCalls.length, 3);
    assert.equal(awakenCalls[2].session_id, "sesn_new_1");
  });
});
