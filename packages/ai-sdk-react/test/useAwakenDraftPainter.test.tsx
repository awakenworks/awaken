import { describe, expect, it, vi } from "vitest";
import {
  latestToolDraft,
  unwrapDraftToolInput,
  unwrapDraftToolOutput,
  useAwakenDraftPainter,
} from "../src/index.js";
import { renderHook } from "./helpers/react-harness.js";

describe("useAwakenDraftPainter & envelope unwrapping", () => {
  it("unwraps Native and MCP/ACP tool input and output envelopes", () => {
    expect(unwrapDraftToolInput({ name: "agent-a" })).toEqual({ name: "agent-a" });
    expect(
      unwrapDraftToolInput({
        server: "awaken-admin",
        tool: "admin_draft_agent",
        arguments: { arguments: { name: "agent-b", model: "gpt-5" } },
      }),
    ).toEqual({ name: "agent-b", model: "gpt-5" });
    expect(
      unwrapDraftToolInput(
        JSON.stringify({
          server: "mcp",
          tool: "draft",
          arguments: { title: "From JSON" },
        }),
      ),
    ).toEqual({ title: "From JSON" });

    expect(
      unwrapDraftToolOutput({
        data: {
          content: [{ type: "text", text: "prose ignored" }],
          isError: false,
          structuredContent: { id: "draft_42", revision: 3 },
        },
      }),
    ).toEqual({ id: "draft_42", revision: 3 });

    expect(
      unwrapDraftToolOutput(JSON.stringify({ result: { ok: true } })),
    ).toEqual({ ok: true });
  });

  it("tracks streaming refinements, deduplicates identical renders, and supports resetKey", async () => {
    const onDraft = vi.fn();

    const makeMessages = (
      input: Record<string, unknown>,
      state: string,
      output?: unknown,
    ) => [
      {
        id: "a1",
        role: "assistant",
        parts: [
          {
            type: "tool-admin_draft_agent",
            toolCallId: "tc_1",
            state,
            input,
            ...(output !== undefined ? { output } : {}),
          },
        ],
      },
    ];

    const streamingMsg = makeMessages(
      { server: "admin", tool: "admin_draft_agent", arguments: { name: "Triage" } },
      "input-streaming",
    );

    const hook = await renderHook(
      ({
        messages,
        resetKey,
        enabled,
      }: {
        messages: ReturnType<typeof makeMessages>;
        resetKey: string;
        enabled: boolean;
      }) =>
        useAwakenDraftPainter(
          messages,
          ["admin_draft_agent", "admin_patch_agent"],
          onDraft,
          { resetKey, enabled },
        ),
      { messages: streamingMsg, resetKey: "thread-1", enabled: true },
    );

    expect(onDraft).toHaveBeenCalledTimes(1);
    expect(onDraft).toHaveBeenLastCalledWith(
      { name: "Triage" },
      { done: false, toolCallId: "tc_1", toolName: "admin_draft_agent" },
    );

    // Identical payload on rerender must be deduplicated
    await hook.rerender({
      messages: [structuredClone(streamingMsg[0]!)],
      resetKey: "thread-1",
      enabled: true,
    });
    expect(onDraft).toHaveBeenCalledTimes(1);

    // Completion with wrapped MCP output triggers once with done: true and unwrapped output
    const completedMsg = makeMessages(
      { server: "admin", tool: "admin_draft_agent", arguments: { name: "Triage" } },
      "output-available",
      { data: { structuredContent: { saved: true, version: 2 } } },
    );
    await hook.rerender({
      messages: completedMsg,
      resetKey: "thread-1",
      enabled: true,
    });
    expect(onDraft).toHaveBeenCalledTimes(2);
    expect(onDraft).toHaveBeenLastCalledWith(
      { name: "Triage" },
      {
        done: true,
        toolCallId: "tc_1",
        toolName: "admin_draft_agent",
        output: { saved: true, version: 2 },
      },
    );

    // Changing resetKey clears dedup cache and repaints
    await hook.rerender({
      messages: completedMsg,
      resetKey: "thread-2",
      enabled: true,
    });
    expect(onDraft).toHaveBeenCalledTimes(3);

    // Disabled painter does not fire on changes
    await hook.rerender({
      messages: makeMessages({ name: "Ignored" }, "input-available"),
      resetKey: "thread-2",
      enabled: false,
    });
    expect(onDraft).toHaveBeenCalledTimes(3);

    expect(
      latestToolDraft(completedMsg, (name) => name.startsWith("admin_"))?.toolName,
    ).toBe("admin_draft_agent");

    await hook.unmount();
  });
});
