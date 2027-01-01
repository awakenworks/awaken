import { createClientTokenProvider } from "@awaken/client-auth";
import { act } from "react";
import { describe, expect, it, vi } from "vitest";
import { useAwakenChat, type AgentUIMessage } from "../src/index.js";
import { renderHook, waitFor } from "./helpers/react-harness.js";

function uiStreamResponse(events: readonly Record<string, unknown>[]): Response {
  const encoder = new TextEncoder();
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const event of events) {
        controller.enqueue(encoder.encode(`data: ${JSON.stringify(event)}\n\n`));
      }
      controller.enqueue(encoder.encode("data: [DONE]\n\n"));
      controller.close();
    },
  });
  return new Response(body, {
    status: 200,
    headers: {
      "content-type": "text/event-stream; charset=utf-8",
      "x-vercel-ai-ui-message-stream": "v1",
    },
  });
}

describe("useAwakenChat", () => {
  it("hydrates history, injects dynamic context, extracts transient data-progress, and enforces anti-rollback", async () => {
    const clockMs = Date.parse("2030-01-01T00:00:00Z");
    let historyItems: AgentUIMessage[] = [
      {
        id: "u_hist",
        role: "user",
        parts: [{ type: "text", text: "Earlier question" }],
      },
      {
        id: "a_hist",
        role: "assistant",
        parts: [{ type: "text", text: "Earlier answer" }],
      },
    ];
    let currentCanvasState = { revision: 1, title: "Draft v1" };
    const postedBodies: Array<{ body: Record<string, unknown>; idem: string | null }> = [];
    const seenActivities: unknown[] = [];

    const provider = createClientTokenProvider({
      tokenEndpoint: "https://app.test/api/token",
      awakenBaseUrl: "https://awaken.test",
      externalThreadId: "thread_1",
      now: () => clockMs,
      fetch: async (url, init) => {
        const href = String(url);
        if (href === "https://app.test/api/token") {
          return new Response(
            JSON.stringify({
              access_token: "aat_test_1", // awaken-allow(secret): synthetic unit test token
              expires_at: new Date(clockMs + 300_000).toISOString(),
              external_thread_id: "thread_1",
              protocols: ["ai-sdk"],
              operations: ["thread.run", "thread.messages.read"],
              endpoints: {
                ai_sdk: "/v1/ai-sdk/threads/thread_1/runs",
              },
            }),
            { status: 200 },
          );
        }
        if (href.endsWith("/messages")) {
          return new Response(JSON.stringify({ items: historyItems }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        if (href.endsWith("/runs") && init?.method === "POST") {
          const parsed = JSON.parse(String(init.body)) as Record<string, unknown>;
          const headers = new Headers(init.headers);
          postedBodies.push({
            body: parsed,
            idem: headers.get("idempotency-key"),
          });
          // Simulate lagging history right after turn 1 (does NOT yet contain assistant reply)
          return uiStreamResponse([
            { type: "start", messageId: "a_turn_1" },
            {
              type: "data-progress",
              data: { stage: "plan", label: "Drafting plan", percent: 40 },
            },
            { type: "text-start", id: "t1" },
            { type: "text-delta", id: "t1", delta: "Updated plan ready." },
            { type: "text-end", id: "t1" },
            { type: "finish", finishReason: "stop" },
          ]);
        }
        return new Response("unexpected", { status: 404 });
      },
    });

    const hook = await renderHook(() =>
      useAwakenChat({
        id: "scope-1",
        provider,
        getContext: () => currentCanvasState,
        onData: (part) => {
          if (part.type === "data-progress") seenActivities.push(part.data);
        },
      }),
    );

    await waitFor(() => {
      expect(hook.result.current.historyStatus).toBe("ready");
      expect(hook.result.current.messages).toHaveLength(2);
    });

    // Mutate dynamic canvas context before sending — prepareSendMessagesRequest must read fresh value
    currentCanvasState = { revision: 2, title: "Draft v2" };

    await act(async () => {
      await hook.result.current.sendMessage({ text: "Refine the draft" });
    });

    await waitFor(() => {
      expect(hook.result.current.status).toBe("ready");
      expect(hook.result.current.messages).toHaveLength(4);
    });

    // Verify dynamic context and Idempotency-Key forwarding
    expect(postedBodies).toHaveLength(1);
    expect(postedBodies[0]?.body["context"]).toEqual({
      revision: 2,
      title: "Draft v2",
    });
    expect(postedBodies[0]?.idem).toBeTruthy();

    // Verify data-progress was observed and cleared after finish
    expect(seenActivities).toEqual([
      { stage: "plan", label: "Drafting plan", percent: 40 },
    ]);
    expect(hook.result.current.activity).toBeUndefined();

    // Anti-rollback: historyItems lagged (still only 2 messages), so local 4 messages MUST NOT be rolled back!
    expect(hook.result.current.messages).toHaveLength(4);
    expect(hook.result.current.messages.at(-1)?.parts).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ type: "text", text: "Updated plan ready." }),
      ]),
    );

    // Once authoritative history catches up, explicit reload replaces with canonical messages
    historyItems = [
      ...historyItems,
      hook.result.current.messages[2]!,
      {
        id: "a_committed_canonical",
        role: "assistant",
        parts: [{ type: "text", text: "Updated plan ready." }],
      },
    ];
    await act(async () => {
      await hook.result.current.reloadHistory();
    });
    expect(hook.result.current.messages.at(-1)?.id).toBe("a_committed_canonical");

    await hook.unmount();
  });

  it("calls explicit DELETE .../runs before local abort on stop(), and keeps stream attached if stop is refused", async () => {
    const events: string[] = [];
    let refuseStop = true;

    const hook = await renderHook(() =>
      useAwakenChat({
        id: "stop-test",
        hydrateHistory: false,
        transport: {
          api: "https://awaken.test/v1/ai-sdk/threads/t_stop/runs",
          fetch: async (_url, init) => {
            if (init?.method === "DELETE") {
              events.push("DELETE");
              if (refuseStop) {
                return new Response("busy", { status: 503 });
              }
              return new Response(null, { status: 204 });
            }
            return new Response("ok", { status: 200 });
          },
        },
      }),
    );

    await expect(hook.result.current.stop()).rejects.toThrow(/refused \(HTTP 503\)/);
    expect(events).toEqual(["DELETE"]);

    refuseStop = false;
    await act(async () => {
      await hook.result.current.stop();
    });
    expect(events).toEqual(["DELETE", "DELETE"]);

    await hook.unmount();
  });

  it("auto-continues once when approval response is submitted via addToolApprovalResponse", async () => {
    let runCount = 0;
    const postedDecisions: unknown[] = [];

    const hook = await renderHook(() =>
      useAwakenChat({
        id: "approval-test",
        hydrateHistory: false,
        autoContinueApprovals: true,
        transport: {
          api: "https://awaken.test/v1/ai-sdk/threads/t_appr/runs",
          fetch: async (_url, init) => {
            runCount += 1;
            const body = JSON.parse(String(init?.body)) as { messages: AgentUIMessage[] };
            postedDecisions.push(body.messages);
            if (runCount === 1) {
              return uiStreamResponse([
                { type: "start", messageId: "a_appr_1" },
                {
                  type: "tool-input-available",
                  toolCallId: "tc_deploy_1",
                  toolName: "deploy_service",
                  input: { target: "prod" },
                  providerExecuted: true,
                },
                {
                  type: "tool-approval-request",
                  approvalId: "tc_deploy_1",
                  toolCallId: "tc_deploy_1",
                },
                { type: "finish", finishReason: "tool-calls" },
              ]);
            }
            return uiStreamResponse([
              { type: "start", messageId: "a_appr_2" },
              { type: "text-start", id: "t_done" },
              { type: "text-delta", id: "t_done", delta: "Deployment succeeded." },
              { type: "text-end", id: "t_done" },
              { type: "finish", finishReason: "stop" },
            ]);
          },
        },
      }),
    );

    await act(async () => {
      await hook.result.current.sendMessage({ text: "Deploy to prod" });
    });

    await waitFor(() => {
      expect(runCount).toBe(1);
      expect(hook.result.current.status).toBe("ready");
    });

    // Submit human approval -> sendAutomaticallyWhen must fire exactly once to continue the run
    await act(async () => {
      await hook.result.current.addToolApprovalResponse({
        id: "tc_deploy_1",
        approved: true,
      });
    });

    await waitFor(() => {
      expect(runCount).toBe(2);
      expect(hook.result.current.status).toBe("ready");
    });

    const lastMessage = hook.result.current.messages.at(-1);
    expect(lastMessage?.parts).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ type: "text", text: "Deployment succeeded." }),
      ]),
    );
    expect(postedDecisions).toHaveLength(2);

    await hook.unmount();
  });

  it("injects bounded user-channel context when contextMarkers is configured", async () => {
    const sentMessages: AgentUIMessage[] = [];
    const onError = vi.fn();

    const hook = await renderHook(() =>
      useAwakenChat({
        id: "markers-test",
        hydrateHistory: false,
        getContext: () => '{"screen":"editor"}',
        contextMarkers: { marker: "[[AWAKEN_CTX]]", closing: "[[/AWAKEN_CTX]]" },
        onError,
        transport: {
          api: "https://awaken.test/v1/ai-sdk/threads/t_ctx/runs",
          fetch: async (_url, init) => {
            const parsed = JSON.parse(String(init?.body)) as {
              messages: AgentUIMessage[];
              context?: unknown;
            };
            expect(parsed.context).toBeUndefined();
            if (parsed.messages[0]) sentMessages.push(parsed.messages[0]);
            return uiStreamResponse([
              { type: "start", messageId: "a_ctx" },
              { type: "text-start", id: "t_ctx" },
              { type: "text-delta", id: "t_ctx", delta: "Done." },
              { type: "text-end", id: "t_ctx" },
              { type: "finish", finishReason: "stop" },
            ]);
          },
        },
      }),
    );

    await act(async () => {
      await hook.result.current.sendMessage({ text: "Update prompt" });
    });

    await waitFor(() => {
      expect(sentMessages).toHaveLength(1);
    });

    expect(sentMessages[0]?.parts[0]).toEqual({
      type: "text",
      text: 'Update prompt\n\n[[AWAKEN_CTX]]{"screen":"editor"}[[/AWAKEN_CTX]]',
    });
    expect(onError).not.toHaveBeenCalled();

    await hook.unmount();
  });
});
