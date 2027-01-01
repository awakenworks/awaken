import { createClientTokenProvider } from "@awaken/client-auth";
import { act } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  useAwakenAttachments,
  useAwakenChat,
  useAwakenObjectPatch,
  type AgentUIMessage,
  type AwakenAttachmentPart,
} from "../src/index.js";
import { renderHook, waitFor } from "./helpers/react-harness.js";

interface NodeIncomingMessage extends AsyncIterable<Uint8Array | string> {
  readonly method?: string;
  readonly url?: string;
  readonly headers: Readonly<Record<string, string | readonly string[] | undefined>>;
}

interface NodeServerResponse {
  readonly headersSent: boolean;
  readonly writableEnded: boolean;
  readonly destroyed: boolean;
  writeHead(statusCode: number, headers?: Readonly<Record<string, string>>): this;
  write(chunk: string | Uint8Array): boolean;
  end(chunk?: string | Uint8Array): this;
  destroy(): this;
  once(event: string, listener: () => void): this;
}

interface NodeHttpServer {
  listen(port: number, hostname: string, callback: () => void): this;
  address(): { readonly port: number } | string | null;
  close(callback: () => void): this;
  closeIdleConnections?: () => void;
  closeAllConnections?: () => void;
  once(event: string, listener: (err: Error) => void): this;
  off(event: string, listener: (err: Error) => void): this;
}

interface NodeHttpModule {
  createServer(
    listener: (req: NodeIncomingMessage, res: NodeServerResponse) => void,
  ): NodeHttpServer;
}

async function loadNodeHttp(): Promise<NodeHttpModule> {
  const specifier: string = "node:http";
  const mod = (await import(specifier)) as NodeHttpModule & {
    readonly default?: NodeHttpModule;
  };
  return mod.default ?? mod;
}

const activeServers: NodeHttpServer[] = [];
const activeOpenResponses: Set<NodeServerResponse> = new Set();

function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function startServer(
  handler: (
    req: NodeIncomingMessage,
    res: NodeServerResponse,
  ) => void | Promise<void>,
): Promise<{ readonly server: NodeHttpServer; readonly baseUrl: string }> {
  const http = await loadNodeHttp();
  const server = http.createServer((req, res) => {
    void Promise.resolve(handler(req, res)).catch((err: unknown) => {
      if (!res.headersSent) {
        res.writeHead(500, { "content-type": "text/plain" });
      }
      if (!res.writableEnded) {
        res.end(err instanceof Error ? err.message : String(err));
      }
    });
  });
  activeServers.push(server);
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
  const address = server.address();
  if (!address || typeof address !== "object") {
    throw new Error("Failed to bind loopback server");
  }
  return { server, baseUrl: `http://127.0.0.1:${address.port}` };
}

async function readBodyText(req: NodeIncomingMessage): Promise<string> {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const chunks: Uint8Array[] = [];
  let totalLength = 0;
  for await (const chunk of req) {
    const bytes = typeof chunk === "string" ? encoder.encode(chunk) : chunk;
    chunks.push(bytes);
    totalLength += bytes.byteLength;
  }
  const merged = new Uint8Array(totalLength);
  let offset = 0;
  for (const chunk of chunks) {
    merged.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return decoder.decode(merged);
}

function makeGrant(token: string, clockMs: number, threadId = "t1") {
  const encodedTid = encodeURIComponent(threadId);
  return {
    access_token: token,
    expires_at: new Date(clockMs + 300_000).toISOString(),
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
  for (const res of activeOpenResponses) {
    if (!res.writableEnded) {
      res.destroy();
    }
  }
  activeOpenResponses.clear();

  while (activeServers.length > 0) {
    const server = activeServers.pop();
    if (server) {
      server.closeIdleConnections?.();
      server.closeAllConnections?.();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  }
});

describe("Real-HTTP Interleaving & Lifecycle Contracts (@awaken/ai-sdk-react)", () => {
  it("retains fresh streamed reply when slower GET .../messages resolves afterward with stale history", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    const staleHistory: AgentUIMessage[] = [
      {
        id: "u_stale_0",
        role: "user",
        parts: [{ type: "text", text: "Earlier prompt" }],
      },
      {
        id: "a_stale_0",
        role: "assistant",
        parts: [{ type: "text", text: "Earlier reply" }],
      },
    ];

    let getMessagesCount = 0;
    const mountGetArrived = deferred();
    const postFinishGetArrived = deferred();
    const releaseStaleGets = deferred();
    let staleResponsesFlushed = 0;

    const { baseUrl } = await startServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");

      if (req.method === "POST" && url.pathname === "/api/token") {
        await readBodyText(req);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(makeGrant("aat_history_1", clockMs, "t1")));
        return;
      }

      if (req.method === "GET" && url.pathname === "/v1/ai-sdk/threads/t1/messages") {
        await readBodyText(req);
        getMessagesCount += 1;
        const callIndex = getMessagesCount;
        activeOpenResponses.add(res);
        res.once("close", () => activeOpenResponses.delete(res));

        if (callIndex === 1) {
          mountGetArrived.resolve();
        } else if (callIndex === 2) {
          postFinishGetArrived.resolve();
        }

        // Hold stale history response until AFTER the fresh stream completes.
        await releaseStaleGets.promise;
        if (res.writableEnded || res.destroyed) return;
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ items: staleHistory }));
        staleResponsesFlushed += 1;
        return;
      }

      if (req.method === "POST" && url.pathname === "/v1/ai-sdk/threads/t1/runs") {
        await readBodyText(req);
        expect(req.headers.authorization).toBe("Bearer aat_history_1");
        res.writeHead(200, {
          "content-type": "text/event-stream; charset=utf-8",
          "x-vercel-ai-ui-message-stream": "v1",
          "cache-control": "no-cache",
        });

        const events = [
          { type: "start", messageId: "a_fresh_1" },
          { type: "text-start", id: "txt_1" },
          { type: "text-delta", id: "txt_1", delta: "Fresh streamed " },
          { type: "text-delta", id: "txt_1", delta: "assistant reply." },
          { type: "text-end", id: "txt_1" },
          { type: "finish", finishReason: "stop" },
        ];
        for (const event of events) {
          res.write(`data: ${JSON.stringify(event)}\n\n`);
          await new Promise((resolve) => setTimeout(resolve, 10));
        }
        res.write("data: [DONE]\n\n");
        res.end();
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

    const onFinish = vi.fn();
    const hook = await renderHook(() =>
      useAwakenChat({
        id: "real-http-anti-rollback",
        provider,
        hydrateHistory: true,
        onFinish,
      }),
    );

    // Ensure the slow mount GET .../messages is already in-flight on the real server.
    await mountGetArrived.promise;

    // Complete a fresh streamed turn while the mount GET is still lagging.
    await act(async () => {
      await hook.result.current.sendMessage({ text: "New live question" });
    });

    await waitFor(() => {
      expect(hook.result.current.status).toBe("ready");
      expect(hook.result.current.messages).toHaveLength(2);
    });

    // Wait for the post-finish authoritative GET .../messages to arrive at the server too.
    await postFinishGetArrived.promise;

    // Now release BOTH delayed stale GET responses after the stream has finished.
    releaseStaleGets.resolve();

    await waitFor(() => {
      expect(staleResponsesFlushed).toBe(2);
      expect(hook.result.current.historyStatus).toBe("ready");
      expect(onFinish).toHaveBeenCalledTimes(1);
    });

    // Give React one extra tick to ensure no delayed state update rolls back messages.
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 30));
    });

    expect(hook.result.current.messages).toHaveLength(2);
    expect(hook.result.current.messages[0]?.parts).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ type: "text", text: "New live question" }),
      ]),
    );
    expect(hook.result.current.messages[1]?.parts).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          type: "text",
          text: "Fresh streamed assistant reply.",
        }),
      ]),
    );

    await hook.unmount();
  });

  it("sends DELETE /v1/ai-sdk/threads/t1/runs (202 Accepted) BEFORE aborting the local hanging SSE stream on stop()", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    const timeline: string[] = [];
    const streamAbortedOnServer = deferred();

    const { baseUrl } = await startServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");

      if (req.method === "POST" && url.pathname === "/api/token") {
        await readBodyText(req);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(makeGrant("aat_stop_real_1", clockMs, "t1")));
        return;
      }

      if (req.method === "POST" && url.pathname === "/v1/ai-sdk/threads/t1/runs") {
        await readBodyText(req);
        expect(req.headers.authorization).toBe("Bearer aat_stop_real_1");
        activeOpenResponses.add(res);

        res.writeHead(200, {
          "content-type": "text/event-stream; charset=utf-8",
          "x-vercel-ai-ui-message-stream": "v1",
          "cache-control": "no-cache",
        });
        res.write(`data: ${JSON.stringify({ type: "start", messageId: "a_hang_1" })}\n\n`);
        res.write(`data: ${JSON.stringify({ type: "text-start", id: "t_hang" })}\n\n`);
        res.write(
          `data: ${JSON.stringify({ type: "text-delta", id: "t_hang", delta: "Working on it..." })}\n\n`,
        );
        timeline.push("POST_STREAM_OPEN");

        res.once("close", () => {
          activeOpenResponses.delete(res);
          if (!res.writableEnded) {
            timeline.push("POST_STREAM_ABORTED");
            streamAbortedOnServer.resolve();
          }
        });
        return;
      }

      if (req.method === "DELETE" && url.pathname === "/v1/ai-sdk/threads/t1/runs") {
        await readBodyText(req);
        expect(req.headers.authorization).toBe("Bearer aat_stop_real_1");
        timeline.push("DELETE_RECEIVED");
        // Small server delay proves client waits for DELETE 202 before aborting POST stream.
        await new Promise((resolve) => setTimeout(resolve, 25));
        res.writeHead(202, { "content-type": "application/json" });
        res.end(JSON.stringify({ id: "run_durable_1", thread_id: "t1" }));
        timeline.push("DELETE_202_SENT");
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

    const hook = await renderHook(() =>
      useAwakenChat({
        id: "real-http-stop-order",
        provider,
        hydrateHistory: false,
      }),
    );

    let sendPromise!: Promise<void>;
    act(() => {
      sendPromise = hook.result.current
        .sendMessage({ text: "Run long job" })
        .catch(() => undefined);
    });

    // Wait until real chunked SSE data has arrived and stream is actively hanging open.
    await waitFor(() => {
      const last = hook.result.current.messages.at(-1);
      expect(last?.role).toBe("assistant");
      expect(last?.parts).toEqual(
        expect.arrayContaining([
          expect.objectContaining({ type: "text", text: "Working on it..." }),
        ]),
      );
    });

    await act(async () => {
      await hook.result.current.stop();
    });

    await Promise.all([streamAbortedOnServer.promise, sendPromise]);

    expect(timeline).toEqual([
      "POST_STREAM_OPEN",
      "DELETE_RECEIVED",
      "DELETE_202_SENT",
      "POST_STREAM_ABORTED",
    ]);
    expect(hook.result.current.status).toBe("ready");

    await hook.unmount();
  });

  it("uploads 2 files and automatically issues 2 real DELETE rollbacks on send failure leaving zero orphaned resources", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let uploadSeq = 0;
    const uploadedHeaders: Array<{ auth: string; idempotencyKey: string }> = [];
    const liveResources = new Map<string, string>();
    const deletedResourceIds: string[] = [];

    const { baseUrl } = await startServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");

      if (req.method === "POST" && url.pathname === "/api/token") {
        await readBodyText(req);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(makeGrant("aat_attach_real_1", clockMs, "t1")));
        return;
      }

      if (
        req.method === "POST" &&
        url.pathname === "/v1/client/threads/t1/attachments"
      ) {
        const raw = await readBodyText(req);
        const auth = String(req.headers.authorization ?? "");
        const idempotencyKey = String(req.headers["idempotency-key"] ?? "");
        expect(auth).toBe("Bearer aat_attach_real_1");
        expect(idempotencyKey.length).toBeGreaterThan(0);
        expect(req.headers["content-type"]).toMatch(/^multipart\/form-data;/i);
        uploadedHeaders.push({ auth, idempotencyKey });

        const filenameMatch = raw.match(/filename="([^"]+)"/);
        const filename = filenameMatch?.[1] ?? `upload_${uploadSeq + 1}`;
        const isImage = filename.endsWith(".png");

        uploadSeq += 1;
        const resourceId = `res_multi_${uploadSeq}`;
        liveResources.set(resourceId, filename);

        res.writeHead(201, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            file_id: `file_${String(uploadSeq).padStart(32, "0")}`,
            resource_id: resourceId,
            mount_path: `/mnt/session/uploads/${filename}`,
            media_type: isImage ? "image/png" : "text/csv",
            filename,
            delivery: isImage ? "image" : "mounted",
          }),
        );
        return;
      }

      if (
        req.method === "DELETE" &&
        url.pathname.startsWith("/v1/client/threads/t1/attachments/")
      ) {
        await readBodyText(req);
        expect(req.headers.authorization).toBe("Bearer aat_attach_real_1");
        const resourceId = decodeURIComponent(
          url.pathname.slice("/v1/client/threads/t1/attachments/".length),
        );
        deletedResourceIds.push(resourceId);
        liveResources.delete(resourceId);
        res.writeHead(204);
        res.end();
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

    const hook = await renderHook(() =>
      useAwakenAttachments({
        provider,
        accept: ["image/*", ".csv"],
      }),
    );

    await waitFor(() => {
      expect(hook.result.current.hasUploadEndpoint).toBe(true);
    });

    const csvFile = new File(["id,value\n1,100\n"], "metrics.csv", {
      type: "text/csv",
    });
    const pngFile = new File([new Uint8Array([137, 80, 78, 71])], "diagram.png", {
      type: "image/png",
    });

    act(() => {
      hook.result.current.enqueue([csvFile, pngFile]);
    });
    expect(hook.result.current.items).toHaveLength(2);

    let capturedParts: readonly AwakenAttachmentPart[] = [];
    await act(async () => {
      await expect(
        hook.result.current.sendWithAttachments(async (parts) => {
          capturedParts = parts;
          // At send time both uploads exist on the server.
          expect(liveResources.size).toBe(2);
          throw new Error("Simulated run submission failure");
        }),
      ).rejects.toThrow(/Simulated run submission failure/);
    });

    expect(uploadedHeaders).toHaveLength(2);
    expect(new Set(uploadedHeaders.map((h) => h.idempotencyKey)).size).toBe(2);
    expect(capturedParts).toHaveLength(2);

    // Server must have received 2 exact DELETE rollbacks and retain zero orphaned resources.
    expect([...deletedResourceIds].sort()).toEqual(["res_multi_1", "res_multi_2"]);
    expect(liveResources.size).toBe(0);

    // Queue/draft recovers cleanly back to queued with stale receipts cleared.
    expect(hook.result.current.items).toHaveLength(2);
    for (const item of hook.result.current.items) {
      expect(item.status).toBe("queued");
      expect(item.receipt).toBeUndefined();
    }

    await hook.unmount();
  });

  it("aborts/supersedes slow chunked request #1 when fast request #2 fires in useAwakenObjectPatch", async () => {
    const req1FirstChunkSent = deferred();
    const releaseReq1Remainder = deferred();
    let req1AbortedOnServer = false;
    let req1FinishedNormallyOnServer = false;

    const { baseUrl } = await startServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");

      if (req.method === "POST" && url.pathname === "/v1/config/assist/suggest") {
        const body = JSON.parse(await readBodyText(req)) as {
          instruction?: string;
        };

        if (body.instruction === "slow-req-1") {
          activeOpenResponses.add(res);
          res.once("close", () => {
            activeOpenResponses.delete(res);
            if (!res.writableEnded) {
              req1AbortedOnServer = true;
            }
          });

          res.writeHead(200, { "content-type": "text/plain; charset=utf-8" });
          res.write(
            '{"id":"prop_stale_1","rationale":"Slow stale suggestion",',
          );
          req1FirstChunkSent.resolve();

          await releaseReq1Remainder.promise;
          if (res.writableEnded || res.destroyed) return;
          res.write(
            '"patches":[{"field":"title","label":"Title","before":"draft","after":"STALE_OVERWRITE"}]}',
          );
          res.end();
          req1FinishedNormallyOnServer = true;
          return;
        }

        if (body.instruction === "fast-req-2") {
          res.writeHead(200, { "content-type": "text/plain; charset=utf-8" });
          res.end(
            JSON.stringify({
              id: "prop_fresh_2",
              rationale: "Fast superseding suggestion",
              patches: [
                {
                  field: "title",
                  label: "Title",
                  before: "draft",
                  after: "FRESH_WINNER",
                },
              ],
            }),
          );
          return;
        }
      }

      res.writeHead(404);
      res.end("not found");
    });

    const finishedIds: Array<string | undefined> = [];
    const onError = vi.fn();

    const hook = await renderHook(() =>
      useAwakenObjectPatch<"title">({
        api: `${baseUrl}/v1/config/assist/suggest`,
        sourceLabel: "AI Proposal",
        onFinish: ({ proposal }) => {
          finishedIds.push(proposal?.id);
        },
        onError,
      }),
    );

    // Fire slow request #1 and wait until its first chunk has been transmitted over real HTTP.
    act(() => {
      hook.result.current.submit({
        instruction: "slow-req-1",
        fields: { title: "draft" },
      });
    });
    await req1FirstChunkSent.promise;

    // Immediately supersede with fast request #2.
    act(() => {
      hook.result.current.submit({
        instruction: "fast-req-2",
        fields: { title: "draft" },
      });
    });

    await waitFor(() => {
      expect(hook.result.current.isComplete).toBe(true);
      expect(hook.result.current.isLoading).toBe(false);
      expect(hook.result.current.proposal?.id).toBe("prop_fresh_2");
    });

    // Release request #1's remaining chunk on the server (if it wasn't already aborted)
    // and verify stale data can NEVER overwrite request #2's proposal.
    releaseReq1Remainder.resolve();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 60));
    });

    expect(hook.result.current.proposal).toEqual({
      id: "prop_fresh_2",
      rationale: "Fast superseding suggestion",
      sourceLabel: "AI Proposal",
      patches: [
        {
          field: "title",
          label: "Title",
          before: "draft",
          after: "FRESH_WINNER",
        },
      ],
    });
    expect(hook.result.current.isComplete).toBe(true);
    expect(hook.result.current.error).toBeUndefined();
    expect(onError).not.toHaveBeenCalled();
    expect(finishedIds).toEqual(["prop_fresh_2"]);
    expect(req1AbortedOnServer).toBe(true);
    expect(req1FinishedNormallyOnServer).toBe(false);

    await hook.unmount();
  });
});
