import assert from "node:assert/strict";
import http from "node:http";
import { afterEach, describe, it } from "node:test";
import {
  createClientTokenProvider,
  deleteThreadAttachment,
  uploadThreadAttachment,
} from "../dist/index.js";

const activeServers = [];

async function startServer(handler) {
  const server = http.createServer(handler);
  activeServers.push(server);
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
  const address = server.address();
  assert.ok(address && typeof address === "object");
  return {
    server,
    baseUrl: `http://127.0.0.1:${address.port}`,
  };
}

async function closeServer(server) {
  server.closeIdleConnections?.();
  server.closeAllConnections?.();
  await new Promise((resolve) => server.close(() => resolve()));
}

async function readBody(req) {
  const chunks = [];
  for await (const chunk of req) {
    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
  }
  return Buffer.concat(chunks);
}

function makeGrantPayload(token, expiresAtMs, threadId = "t1") {
  const encodedTid = encodeURIComponent(threadId);
  return {
    access_token: token,
    expires_at: new Date(expiresAtMs).toISOString(),
    external_thread_id: threadId,
    protocols: ["ai-sdk"],
    operations: [
      "thread.run",
      "thread.messages.read",
      "thread.attachments.upload",
    ],
    endpoints: {
      ai_sdk: `/v1/ai-sdk/threads/${encodedTid}/runs`,
      attachments: `/v1/client/threads/${encodedTid}/attachments`,
    },
  };
}

afterEach(async () => {
  while (activeServers.length > 0) {
    const server = activeServers.pop();
    if (server) {
      await closeServer(server);
    }
  }
});

describe("Real-HTTP Concurrency & Confinement Contracts (@awaken/client-auth)", () => {
  it("coalesces single-flight renewal under 5 concurrent 401 responses over real HTTP", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let tokenCalls = 0;
    const messageAuthHeaders = [];

    const { baseUrl } = await startServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");

      if (req.method === "POST" && url.pathname === "/api/token") {
        const body = JSON.parse((await readBody(req)).toString("utf8"));
        assert.equal(body.external_thread_id, "t1");
        tokenCalls += 1;
        const issuedSeq = tokenCalls;
        // Delay slightly so concurrent requests overlap over real loopback TCP.
        await new Promise((resolve) => setTimeout(resolve, 25));
        res.writeHead(200, {
          "content-type": "application/json",
          "cache-control": "no-store",
        });
        res.end(
          JSON.stringify(
            makeGrantPayload(`aat_rotating_${issuedSeq}`, clockMs + 300_000, "t1"),
          ),
        );
        return;
      }

      if (req.method === "GET" && url.pathname === "/v1/ai-sdk/threads/t1/messages") {
        await readBody(req);
        const auth = req.headers.authorization ?? "";
        messageAuthHeaders.push(auth);
        if (auth === "Bearer aat_rotating_1") {
          res.writeHead(401, { "content-type": "application/json" });
          res.end(JSON.stringify({ error: "token_revoked" }));
          return;
        }
        if (auth === "Bearer aat_rotating_2") {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(
            JSON.stringify({
              items: [
                {
                  id: "m_1",
                  role: "assistant",
                  parts: [{ type: "text", text: "renewed-ok" }],
                },
              ],
            }),
          );
          return;
        }
        res.writeHead(403, { "content-type": "text/plain" });
        res.end("unexpected token");
        return;
      }

      res.writeHead(404);
      res.end("not found");
    });

    const provider = createClientTokenProvider({
      tokenEndpoint: `${baseUrl}/api/token`,
      awakenBaseUrl: baseUrl,
      externalThreadId: "t1",
      now: () => clockMs,
    });

    const messagesUrl = `${baseUrl}/v1/ai-sdk/threads/t1/messages`;
    const responses = await Promise.all(
      Array.from({ length: 5 }, () =>
        provider.authorizedFetch(messagesUrl, { method: "GET" }),
      ),
    );

    const payloads = await Promise.all(
      responses.map(async (resp) => {
        assert.equal(resp.status, 200);
        return resp.json();
      }),
    );

    assert.equal(
      tokenCalls,
      2,
      "expected 1 initial mint + 1 single-flight renewal under 5 concurrent 401s",
    );
    assert.equal(payloads.length, 5);
    for (const payload of payloads) {
      assert.equal(payload.items[0].parts[0].text, "renewed-ok");
    }

    const firstAttempt401s = messageAuthHeaders.filter(
      (h) => h === "Bearer aat_rotating_1",
    );
    const secondAttempt200s = messageAuthHeaders.filter(
      (h) => h === "Bearer aat_rotating_2",
    );
    assert.equal(firstAttempt401s.length, 5);
    assert.equal(secondAttempt200s.length, 5);
  });

  it("coalesces proactive single-flight renewal near expiry across 5 concurrent requests", async () => {
    let clockMs = Date.parse("2030-01-01T00:00:00Z");
    let tokenCalls = 0;
    const seenAuths = [];

    const { baseUrl } = await startServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");

      if (req.method === "POST" && url.pathname === "/api/token") {
        await readBody(req);
        tokenCalls += 1;
        const seq = tokenCalls;
        await new Promise((resolve) => setTimeout(resolve, 25));
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify(
            makeGrantPayload(`aat_proactive_${seq}`, clockMs + 300_000, "t1"),
          ),
        );
        return;
      }

      if (req.method === "GET" && url.pathname === "/v1/ai-sdk/threads/t1/messages") {
        await readBody(req);
        seenAuths.push(req.headers.authorization ?? "");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ items: [] }));
        return;
      }

      res.writeHead(404);
      res.end("not found");
    });

    const provider = createClientTokenProvider({
      tokenEndpoint: `${baseUrl}/api/token`,
      awakenBaseUrl: baseUrl,
      externalThreadId: "t1",
      refreshBufferMs: 60_000,
      now: () => clockMs,
    });

    const messagesUrl = `${baseUrl}/v1/ai-sdk/threads/t1/messages`;

    // Initial request mints token #1.
    const warmup = await provider.authorizedFetch(messagesUrl, { method: "GET" });
    assert.equal(warmup.status, 200);
    await warmup.json();
    assert.equal(tokenCalls, 1);
    assert.deepEqual(seenAuths, ["Bearer aat_proactive_1"]);

    // Advance clock to 50s before expiry (inside refreshBufferMs = 60_000ms).
    clockMs += 250_000;

    const concurrent = await Promise.all(
      Array.from({ length: 5 }, () =>
        provider.authorizedFetch(messagesUrl, { method: "GET" }),
      ),
    );
    for (const resp of concurrent) {
      assert.equal(resp.status, 200);
      await resp.json();
    }

    assert.equal(
      tokenCalls,
      2,
      "expected exactly 1 proactive renewal call across 5 concurrent requests",
    );
    assert.deepEqual(seenAuths.slice(1), [
      "Bearer aat_proactive_2",
      "Bearer aat_proactive_2",
      "Bearer aat_proactive_2",
      "Bearer aat_proactive_2",
      "Bearer aat_proactive_2",
    ]);
  });

  it("enforces destination confinement before TCP I/O and completes real multipart POST + DELETE rollback", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let foreignRequests = 0;
    let unexpectedAllowedRequests = 0;
    const uploads = [];
    const deletes = [];

    const foreign = await startServer(async (req, res) => {
      await readBody(req);
      foreignRequests += 1;
      res.writeHead(200, { "content-type": "text/plain" });
      res.end("foreign reached");
    });

    const allowed = await startServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");

      if (req.method === "POST" && url.pathname === "/api/token") {
        await readBody(req);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify(
            makeGrantPayload("aat_confined_real_1", clockMs + 300_000, "t1"),
          ),
        );
        return;
      }

      if (
        req.method === "POST" &&
        url.pathname === "/v1/client/threads/t1/attachments"
      ) {
        const raw = (await readBody(req)).toString("utf8");
        uploads.push({
          auth: req.headers.authorization ?? "",
          idempotencyKey: req.headers["idempotency-key"] ?? "",
          contentType: req.headers["content-type"] ?? "",
          raw,
        });
        res.writeHead(201, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            file_id: "file_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            resource_id: "res_real_42",
            mount_path: "/mnt/session/uploads/sales.csv",
            media_type: "text/csv",
            filename: "sales.csv",
            delivery: "mounted",
          }),
        );
        return;
      }

      if (
        req.method === "DELETE" &&
        url.pathname === "/v1/client/threads/t1/attachments/res_real_42"
      ) {
        await readBody(req);
        deletes.push({
          path: url.pathname,
          auth: req.headers.authorization ?? "",
        });
        res.writeHead(204);
        res.end();
        return;
      }

      await readBody(req);
      unexpectedAllowedRequests += 1;
      res.writeHead(403, { "content-type": "text/plain" });
      res.end("unexpected allowed server hit");
    });

    const provider = createClientTokenProvider({
      tokenEndpoint: `${allowed.baseUrl}/api/token`,
      awakenBaseUrl: allowed.baseUrl,
      externalThreadId: "t1",
      now: () => clockMs,
    });

    // Prime token grant.
    await provider.getGrant();

    const forbiddenTargets = [
      // Foreign origin
      {
        url: `${foreign.baseUrl}/v1/ai-sdk/threads/t1/messages`,
        method: "GET",
      },
      {
        url: `${foreign.baseUrl}/v1/client/threads/t1/attachments`,
        method: "POST",
      },
      // ../ path traversal
      {
        url: `${allowed.baseUrl}/v1/client/threads/t1/attachments/../../sessions`,
        method: "DELETE",
      },
      {
        url: `${allowed.baseUrl}/v1/ai-sdk/threads/t1/../t2/messages`,
        method: "GET",
      },
      // Foreign thread IDs
      {
        url: `${allowed.baseUrl}/v1/ai-sdk/threads/t2/messages`,
        method: "GET",
      },
      {
        url: `${allowed.baseUrl}/v1/client/threads/t2/attachments`,
        method: "POST",
      },
      // Non-DELETE methods on attachment child URLs
      {
        url: `${allowed.baseUrl}/v1/client/threads/t1/attachments/res_real_42`,
        method: "GET",
      },
      {
        url: `${allowed.baseUrl}/v1/client/threads/t1/attachments/res_real_42`,
        method: "POST",
      },
      {
        url: `${allowed.baseUrl}/v1/client/threads/t1/attachments/res_real_42`,
        method: "PUT",
      },
      // Nested segments under attachment child URL
      {
        url: `${allowed.baseUrl}/v1/client/threads/t1/attachments/res_real_42/extra`,
        method: "DELETE",
      },
    ];

    for (const target of forbiddenTargets) {
      await assert.rejects(
        () => provider.authorizedFetch(target.url, { method: target.method }),
        /unauthorized destination/,
        `expected rejection for ${target.method} ${target.url}`,
      );
    }

    assert.equal(
      foreignRequests,
      0,
      "foreign loopback server must receive 0 TCP requests",
    );
    assert.equal(
      unexpectedAllowedRequests,
      0,
      "allowed loopback server must receive 0 forbidden requests",
    );

    // Valid multipart POST upload to endpoints.attachments over real HTTP.
    const file = new File(["quarter,revenue\nQ1,4200\n"], "sales.csv", {
      type: "text/csv",
    });
    const receipt = await uploadThreadAttachment(provider, file, {
      mountPath: "/mnt/session/uploads/sales.csv",
      idempotencyKey: "idem-real-http-001",
    });

    assert.deepEqual(receipt, {
      file_id: "file_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      resource_id: "res_real_42",
      mount_path: "/mnt/session/uploads/sales.csv",
      media_type: "text/csv",
      filename: "sales.csv",
      delivery: "mounted",
    });

    assert.equal(uploads.length, 1);
    assert.equal(uploads[0].auth, "Bearer aat_confined_real_1");
    assert.equal(uploads[0].idempotencyKey, "idem-real-http-001");
    assert.match(uploads[0].contentType, /^multipart\/form-data;\s*boundary=/i);
    assert.match(uploads[0].raw, /filename="sales\.csv"/);
    assert.match(uploads[0].raw, /quarter,revenue\nQ1,4200\n/);
    assert.match(uploads[0].raw, /name="mount_path"[\s\S]*\/mnt\/session\/uploads\/sales\.csv/);

    // Valid DELETE rollback to `${endpoints.attachments}/{resource_id}` over real HTTP.
    await deleteThreadAttachment(provider, receipt.resource_id);

    assert.deepEqual(deletes, [
      {
        path: "/v1/client/threads/t1/attachments/res_real_42",
        auth: "Bearer aat_confined_real_1",
      },
    ]);
    assert.equal(foreignRequests, 0);
    assert.equal(unexpectedAllowedRequests, 0);
  });
});
