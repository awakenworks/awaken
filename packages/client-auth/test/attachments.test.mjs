import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  createClientTokenProvider,
  deleteThreadAttachment,
  uploadThreadAttachment,
} from "../dist/index.js";
import {
  deleteThreadAttachment as deleteSubpath,
  uploadThreadAttachment as uploadSubpath,
} from "../dist/attachments.js";

function makeGrant(token, expiresAtMs, overrides = {}) {
  return {
    access_token: token,
    expires_at: new Date(expiresAtMs).toISOString(),
    external_thread_id: "chat/42",
    protocols: ["ai-sdk"],
    operations: ["thread.run", "thread.messages.read", "thread.attachments.upload"],
    endpoints: {
      ai_sdk: "/v1/ai-sdk/threads/chat%2F42/runs",
      attachments: "/v1/client/threads/chat%2F42/attachments",
    },
    ...overrides,
  };
}

describe("DT-ATTACHMENTS: allowlist confinement, upload, idempotency, and DELETE rollback", () => {
  it("exports attachment helpers from both main entry and ./attachments subpath", () => {
    assert.equal(uploadThreadAttachment, uploadSubpath);
    assert.equal(deleteThreadAttachment, deleteSubpath);
  });

  it("rejects attachments when endpoints.attachments is absent on the current grant", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let dataCalls = 0;

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url) => {
        if (String(url) === "https://app.test/api/token") {
          return new Response(
            JSON.stringify(
              makeGrant("tok_no_attach", clockMs + 300_000, {
                operations: ["thread.run", "thread.messages.read"],
                endpoints: { ai_sdk: "/v1/ai-sdk/threads/chat%2F42/runs" },
              }),
            ),
            { status: 200 },
          );
        }
        dataCalls += 1;
        return new Response("{}", { status: 200 });
      },
    });

    await assert.rejects(() => provider.attachmentsUrl(), /does not grant attachments/);
    await assert.rejects(
      () =>
        provider.authorizedFetch(
          "https://awaken.test/v1/client/threads/chat%2F42/attachments",
          { method: "POST" },
        ),
      /unauthorized destination/,
    );
    await assert.rejects(
      () =>
        provider.authorizedFetch(
          "https://awaken.test/v1/client/threads/chat%2F42/attachments/res_1",
          { method: "DELETE" },
        ),
      /unauthorized destination/,
    );

    const blob = new Blob(["hello"], { type: "text/plain" });
    await assert.rejects(
      () => uploadThreadAttachment(provider, blob),
      /does not grant attachments/,
    );
    await assert.rejects(
      () => deleteThreadAttachment(provider, "res_1"),
      /does not grant attachments/,
    );
    assert.equal(dataCalls, 0, "no ungranted attachment call may touch fetch");
  });

  it("enforces strict allowlist confinement for attachments and DELETE rollback paths", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    const seen = [];

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://app.test/awaken",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url, init) => {
        if (String(url) === "https://app.test/api/token") {
          return new Response(
            JSON.stringify(makeGrant("tok_attach", clockMs + 300_000)),
            { status: 200 },
          );
        }
        seen.push({
          url: String(url),
          method: init?.method ?? "GET",
          auth: new Headers(init?.headers).get("authorization"),
          credentials: init?.credentials,
          redirect: init?.redirect,
        });
        return new Response(null, { status: 204 });
      },
    });

    assert.equal(
      await provider.attachmentsUrl(),
      "https://app.test/awaken/v1/client/threads/chat%2F42/attachments",
    );

    // Allowed: exact attachments URL and single-segment DELETE rollback URL
    await provider.authorizedFetch(
      "https://app.test/awaken/v1/client/threads/chat%2F42/attachments",
      { method: "POST" },
    );
    await provider.authorizedFetch(
      "https://app.test/awaken/v1/client/threads/chat%2F42/attachments/res_abc",
      { method: "DELETE" },
    );
    assert.equal(seen.length, 2);
    for (const req of seen) {
      assert.equal(req.auth, "Bearer tok_attach");
      assert.equal(req.credentials, "omit");
      assert.equal(req.redirect, "error");
    }

    // Forbidden: non-DELETE on child resource, nested segments, traversal, foreign thread, wrong origin
    const forbidden = [
      {
        url: "https://app.test/awaken/v1/client/threads/chat%2F42/attachments/res_abc",
        method: "GET",
      },
      {
        url: "https://app.test/awaken/v1/client/threads/chat%2F42/attachments/res_abc",
        method: "POST",
      },
      {
        url: "https://app.test/awaken/v1/client/threads/chat%2F42/attachments/res_abc/extra",
        method: "DELETE",
      },
      {
        url: "https://app.test/awaken/v1/client/threads/chat%2F42/attachments/../../sessions",
        method: "DELETE",
      },
      {
        url: "https://app.test/awaken/v1/client/threads/other/attachments",
        method: "POST",
      },
      {
        url: "https://evil.example/awaken/v1/client/threads/chat%2F42/attachments",
        method: "POST",
      },
    ];

    for (const item of forbidden) {
      await assert.rejects(
        () => provider.authorizedFetch(item.url, { method: item.method }),
        /unauthorized destination/,
      );
    }
    assert.equal(seen.length, 2, "forbidden attachment requests must never reach fetch");
  });

  it("uploads multipart file with mount_path & Idempotency-Key, retries once on 401, and rolls back via DELETE", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let tokenCalls = 0;
    const uploads = [];
    const deletes = [];

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url, init) => {
        const href = String(url);
        if (href === "https://app.test/api/token") {
          tokenCalls += 1;
          return new Response(
            JSON.stringify(makeGrant(`tok_${tokenCalls}`, clockMs + 300_000)),
            { status: 200 },
          );
        }
        const headers = new Headers(init?.headers);
        const auth = headers.get("authorization");
        if (init?.method === "POST") {
          assert(init.body instanceof FormData, "upload body must be FormData");
          const uploadedFile = init.body.get("file");
          const mountPath = init.body.get("mount_path");
          uploads.push({
            href,
            auth,
            idempotencyKey: headers.get("idempotency-key"),
            filename: uploadedFile instanceof File ? uploadedFile.name : undefined,
            size: uploadedFile instanceof Blob ? uploadedFile.size : undefined,
            mountPath,
          });
          if (auth === "Bearer tok_1") {
            return new Response("expired", { status: 401 });
          }
          return new Response(
            JSON.stringify({
              file_id: "file_0123456789abcdef0123456789abcdef",
              resource_id: "res/99",
              mount_path: "/mnt/session/uploads/data.csv",
              media_type: "text/csv",
              filename: "data.csv",
              delivery: "mounted",
            }),
            { status: 201, headers: { "content-type": "application/json" } },
          );
        }
        if (init?.method === "DELETE") {
          deletes.push({ href, auth });
          return new Response(null, { status: 204 });
        }
        return new Response("unexpected", { status: 405 });
      },
    });

    const file = new File(["col1,col2\n1,2\n"], "data.csv", { type: "text/csv" });
    const receipt = await uploadThreadAttachment(provider, file, {
      mountPath: "/mnt/session/uploads/data.csv",
      idempotencyKey: "upload-idem-1",
    });

    assert.equal(tokenCalls, 2, "401 triggers one refresh");
    assert.equal(uploads.length, 2);
    assert.equal(uploads[0].idempotencyKey, "upload-idem-1");
    assert.equal(uploads[1].idempotencyKey, "upload-idem-1");
    assert.equal(uploads[1].filename, "data.csv");
    assert.equal(uploads[1].mountPath, "/mnt/session/uploads/data.csv");
    assert.deepEqual(receipt, {
      file_id: "file_0123456789abcdef0123456789abcdef",
      resource_id: "res/99",
      mount_path: "/mnt/session/uploads/data.csv",
      media_type: "text/csv",
      filename: "data.csv",
      delivery: "mounted",
    });

    await deleteThreadAttachment(provider, receipt.resource_id);
    assert.deepEqual(deletes, [
      {
        href: "https://awaken.test/v1/client/threads/chat%2F42/attachments/res%2F99",
        auth: "Bearer tok_2",
      },
    ]);
  });

  it("rejects failed HTTP responses, invalid receipts, and empty resourceId", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let mode = "http-413";

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "chat/42",
      now: () => clockMs,
      fetch: async (url, init) => {
        if (String(url) === "https://app.test/api/token") {
          return new Response(
            JSON.stringify(makeGrant("tok_err", clockMs + 300_000)),
            { status: 200 },
          );
        }
        if (init?.method === "DELETE") {
          return new Response("not found", { status: 404 });
        }
        if (mode === "http-413") {
          return new Response("too large", { status: 413 });
        }
        return new Response(JSON.stringify({ file_id: "file_1", delivery: "unknown" }), {
          status: 200,
        });
      },
    });

    const blob = new Blob(["abc"], { type: "text/plain" });
    await assert.rejects(
      () => uploadThreadAttachment(provider, blob),
      /Attachment upload failed \(HTTP 413\)/,
    );

    mode = "bad-receipt";
    await assert.rejects(
      () => uploadThreadAttachment(provider, blob),
      /incomplete receipt/,
    );

    await assert.rejects(
      () => deleteThreadAttachment(provider, "   "),
      /resourceId must not be empty/,
    );
    await assert.rejects(
      () => deleteThreadAttachment(provider, "res_missing"),
      /Attachment delete failed \(HTTP 404\)/,
    );
  });
});
