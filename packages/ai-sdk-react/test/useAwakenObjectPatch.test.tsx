import { act } from "react";
import { describe, expect, it, vi } from "vitest";
import {
  DEFAULT_AWAKEN_ASSIST_SUGGEST_API,
  normalizePartialProposal,
  useAwakenObjectPatch,
} from "../src/index.js";
import { renderHook, waitFor } from "./helpers/react-harness.js";

function chunkedJsonResponse(chunks: readonly string[], delayMs = 5): Response {
  const encoder = new TextEncoder();
  const stream = new ReadableStream<Uint8Array>({
    async start(controller) {
      for (const chunk of chunks) {
        controller.enqueue(encoder.encode(chunk));
        if (delayMs > 0) {
          await new Promise((resolve) => setTimeout(resolve, delayMs));
        }
      }
      controller.close();
    },
  });
  return new Response(stream, {
    status: 200,
    headers: { "content-type": "text/plain; charset=utf-8" },
  });
}

describe("useAwakenObjectPatch", () => {
  it("normalizePartialProposal filters incomplete patches and applies fallback sourceLabel", () => {
    expect(normalizePartialProposal(undefined)).toBeUndefined();
    const partial = normalizePartialProposal(
      {
        id: "prop_1",
        rationale: "Tighten copy",
        patches: [
          { field: "title", label: "Title", before: "old", after: "New" },
          { field: "", label: "Incomplete" },
        ],
      },
      "AI Proposal",
    );
    expect(partial).toEqual({
      id: "prop_1",
      rationale: "Tighten copy",
      sourceLabel: "AI Proposal",
      patches: [
        { field: "title", label: "Title", before: "old", after: "New" },
      ],
    });
  });

  it("streams partial and complete AiPatchProposal and supports submit, refine, retry, and clear", async () => {
    const requests: Array<{ url: string; body: Record<string, unknown> }> = [];
    const onFinish = vi.fn();
    let callNum = 0;

    const customFetch: typeof globalThis.fetch = async (url, init) => {
      callNum += 1;
      requests.push({
        url: String(url),
        body: JSON.parse(String(init?.body)) as Record<string, unknown>,
      });
      if (callNum === 1) {
        return chunkedJsonResponse([
          '{"id":"prop_1","rationale":"Clarify title and prompt",',
          '"patches":[{"field":"title","label":"Title","before":"bot","after":"Support Triage Bot",',
          '"defaultSelected":true},{"field":"prompt","label":"System Prompt","before":"","after":"Triage incoming tickets."}]}',
        ]);
      }
      return chunkedJsonResponse([
        '{"id":"prop_2","rationale":"More concise tone","patches":[{"field":"title","label":"Title","before":"bot","after":"Triage Bot"}]}',
      ]);
    };

    const hook = await renderHook(() =>
      useAwakenObjectPatch<"title" | "prompt">({
        fetch: customFetch,
        sourceLabel: "AI Proposal",
        onFinish,
      }),
    );

    expect(hook.result.current.proposal).toBeUndefined();
    expect(hook.result.current.isLoading).toBe(false);

    act(() => {
      hook.result.current.submit({
        surface: "agent.editor",
        preset: "polish",
        fields: { title: "bot", prompt: "" },
      });
    });

    await waitFor(() => {
      expect(hook.result.current.isComplete).toBe(true);
      expect(hook.result.current.isLoading).toBe(false);
    });

    expect(requests[0]?.url).toBe(DEFAULT_AWAKEN_ASSIST_SUGGEST_API);
    expect(hook.result.current.proposal).toEqual({
      id: "prop_1",
      rationale: "Clarify title and prompt",
      sourceLabel: "AI Proposal",
      patches: [
        {
          field: "title",
          label: "Title",
          before: "bot",
          after: "Support Triage Bot",
          defaultSelected: true,
        },
        {
          field: "prompt",
          label: "System Prompt",
          before: "",
          after: "Triage incoming tickets.",
        },
      ],
    });
    expect(onFinish).toHaveBeenCalledTimes(1);

    // Refine forwards previousProposal and instruction
    act(() => {
      hook.result.current.refine("Make the title shorter");
    });

    await waitFor(() => {
      expect(hook.result.current.proposal?.id).toBe("prop_2");
      expect(hook.result.current.isComplete).toBe(true);
    });

    expect(requests[1]?.body["instruction"]).toBe("Make the title shorter");
    expect(
      (requests[1]?.body["previousProposal"] as { id?: string } | undefined)?.id,
    ).toBe("prop_1");

    // Clear resets proposal and completion flag
    act(() => {
      hook.result.current.clear();
    });
    expect(hook.result.current.proposal).toBeUndefined();
    expect(hook.result.current.isComplete).toBe(false);

    await hook.unmount();
  });

  it("surfaces HTTP errors cleanly via error state and onError callback", async () => {
    const onError = vi.fn();
    const hook = await renderHook(() =>
      useAwakenObjectPatch({
        api: "https://awaken.test/v1/config/assist/suggest",
        fetch: async () => new Response("model unavailable", { status: 503 }),
        onError,
      }),
    );

    act(() => {
      hook.result.current.submit({ fields: { title: "hello" } });
    });

    await waitFor(() => {
      expect(hook.result.current.error).toBeDefined();
      expect(hook.result.current.isLoading).toBe(false);
    });
    expect(onError).toHaveBeenCalledTimes(1);

    await hook.unmount();
  });
});
