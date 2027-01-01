import {
  ChatApproval,
  ChatComposer,
  ChatMarkdown,
  ChatMessage,
  ChatThinking,
  ReasoningBlock,
  ToolCallGroup,
} from "@awaken/ui/ai";
import { createElement } from "react";
import { describe, expect, it, vi } from "vitest";
import type { AgentUIMessage } from "../src/index.js";
import {
  AwakenConversationView,
  createToolUiRegistry,
  extractToolPartView,
  resolveToolRenderer,
  type AwakenConversationUiComponents,
} from "../src/ui/index.js";
import { renderElement } from "./helpers/react-harness.js";

// Compile-time proof that real `@awaken/ui` v0.26 components satisfy the
// structural `AwakenConversationUiComponents` contract with zero casts.
const _awakenUiStructuralCheck: AwakenConversationUiComponents = {
  ChatMessage,
  ChatComposer,
  ChatApproval,
  ChatThinking,
  ReasoningBlock,
  ToolCallGroup,
  ChatMarkdown,
};
void _awakenUiStructuralCheck;

describe("ToolUiRegistry & AwakenConversationView", () => {
  it("resolves exact entries, ordered matchers, and fallback renderers", () => {
    const exactRenderer = { label: "Draft Agent", mode: "both" as const };
    const prefixRenderer = { label: "Admin Tool", mode: "inline" as const };
    const fallbackRenderer = { label: "Generic Tool", mode: "inline" as const };

    const registry = createToolUiRegistry(
      { admin_draft_agent: exactRenderer },
      {
        matchers: [
          {
            match: (name) => name.startsWith("admin_"),
            renderer: prefixRenderer,
          },
        ],
        fallback: fallbackRenderer,
      },
    );

    expect(resolveToolRenderer(registry, "admin_draft_agent")).toBe(exactRenderer);
    expect(resolveToolRenderer(registry, "admin_patch_skill")).toBe(prefixRenderer);
    expect(resolveToolRenderer(registry, "search_docs")).toBe(fallbackRenderer);

    const view = extractToolPartView({
      type: "tool-admin_draft_agent",
      toolCallId: "tc_1",
      state: "output-available",
      input: { server: "mcp", tool: "admin_draft_agent", arguments: { name: "Bot" } },
      output: { data: { structuredContent: { id: "agt_1" } } },
    });
    expect(view).toMatchObject({
      toolCallId: "tc_1",
      toolName: "admin_draft_agent",
      unwrappedInput: { name: "Bot" },
      unwrappedOutput: { id: "agt_1" },
      done: true,
    });
  });

  it("renders messages, data-progress, inline ToolUiRegistry cards, canvas notifications, approvals, and composer actions", async () => {
    const onCanvasUpdate = vi.fn();
    const onOpenCanvas = vi.fn();
    const onToolApprovalResponse = vi.fn();
    const onSend = vi.fn();

    const registry = createToolUiRegistry({
      draft_deployment: {
        mode: "both",
        onCanvasUpdate,
        renderInline: ({ part }) =>
          createElement(
            "div",
            { "data-inline-card": part.toolCallId },
            `Inline Draft: ${String(part.unwrappedInput?.["name"] ?? "")}`,
          ),
      },
    });

    const messages: AgentUIMessage[] = [
      {
        id: "u1",
        role: "user",
        parts: [
          {
            type: "text",
            text: 'Deploy nightly job\n\n[[CTX]]{"hidden":1}[[/CTX]]',
          },
          {
            type: "data-awaken-file",
            data: {
              object: "awaken.file_reference",
              fileRef: "file_0123456789abcdef0123456789abcdef",
              kind: "mounted",
              mountPath: "/mnt/session/uploads/config.yaml",
              filename: "config.yaml",
            },
          },
        ],
      },
      {
        id: "a1",
        role: "assistant",
        parts: [
          { type: "text", text: "Prepared deployment draft." },
          {
            type: "tool-draft_deployment",
            toolCallId: "tc_dep_1",
            state: "approval-requested",
            input: { name: "nightly-sync" },
            approval: { id: "tc_dep_1" },
          },
          {
            type: "tool-lookup_env",
            toolCallId: "tc_env_1",
            state: "output-available",
            input: { env: "prod" },
            output: { ready: true },
          },
        ],
      },
    ];

    const tree = await renderElement(
      createElement(AwakenConversationView, {
        messages,
        status: "ready",
        activity: { stage: "validate", label: "Validating manifest", percent: 75 },
        toolRegistry: registry,
        contextMarkers: { marker: "[[CTX]]", closing: "[[/CTX]]" },
        onOpenCanvas,
        onToolApprovalResponse,
        onSend,
      }),
    );

    const text = tree.container.textContent;
    expect(text).toContain("Deploy nightly job");
    expect(text).not.toContain("[[CTX]]");
    expect(text).toContain("config.yaml");
    expect(text).toContain("/mnt/session/uploads/config.yaml");
    expect(text).toContain("Prepared deployment draft.");
    expect(text).toContain("Inline Draft: nightly-sync");
    expect(text).toContain("1 tool call");
    expect(text).toContain("Validating manifest");
    expect(text).toContain("75%");

    // Canvas notification fired once for mode: "both"
    expect(onCanvasUpdate).toHaveBeenCalledTimes(1);
    expect(onOpenCanvas).toHaveBeenCalledTimes(1);
    expect(onOpenCanvas).toHaveBeenCalledWith(
      expect.objectContaining({
        toolCallId: "tc_dep_1",
        toolName: "draft_deployment",
        unwrappedInput: { name: "nightly-sync" },
        done: false,
      }),
    );

    // Rerender with identical messages must not duplicate canvas notification
    await tree.rerender(
      createElement(AwakenConversationView, {
        messages: [...messages],
        status: "ready",
        toolRegistry: registry,
        contextMarkers: { marker: "[[CTX]]", closing: "[[/CTX]]" },
        onOpenCanvas,
        onToolApprovalResponse,
        onSend,
      }),
    );
    expect(onOpenCanvas).toHaveBeenCalledTimes(1);

    // Clicking Approve triggers onToolApprovalResponse
    const approveBtn = tree.container.query(
      (el) => el.tagName === "BUTTON" && el.textContent === "Approve",
    );
    expect(approveBtn).toBeDefined();
    await tree.click(approveBtn!);
    expect(onToolApprovalResponse).toHaveBeenCalledWith({
      id: "tc_dep_1",
      approved: true,
    });

    // Typing into composer and submitting triggers onSend
    const textarea = tree.container.query((el) => el.tagName === "TEXTAREA");
    const form = tree.container.query((el) => el.tagName === "FORM");
    expect(textarea).toBeDefined();
    expect(form).toBeDefined();
    await tree.setInputValue(textarea!, "Ship it");
    await tree.submitForm(form!);
    expect(onSend).toHaveBeenCalledWith("Ship it");

    await tree.unmount();
  });

  it("forwards composerTrailingActions and composerTestIds to custom and fallback composers", async () => {
    const received: Array<{ trailingActions?: unknown; testIds?: unknown }> = [];
    const CustomComposer = (props: { trailingActions?: unknown; testIds?: unknown }) => {
      received.push({ trailingActions: props.trailingActions, testIds: props.testIds });
      return createElement("div", { "data-custom-composer": "true" }, props.trailingActions as never);
    };
    const trailing = createElement("button", { type: "button" }, "Voice");
    const testIds = { input: "chat-in", send: "chat-send", stop: "chat-stop" };

    const customTree = await renderElement(
      createElement(AwakenConversationView, {
        messages: [],
        onSend: () => {},
        composerTrailingActions: trailing,
        composerTestIds: testIds,
        components: { ChatComposer: CustomComposer as never },
      }),
    );
    expect(received).toHaveLength(1);
    expect(received[0]?.testIds).toEqual(testIds);
    expect(customTree.container.textContent).toContain("Voice");
    await customTree.unmount();

    const fallbackTree = await renderElement(
      createElement(AwakenConversationView, {
        messages: [],
        onSend: () => {},
        composerTrailingActions: trailing,
        composerTestIds: testIds,
      }),
    );
    expect(fallbackTree.container.textContent).toContain("Voice");
    expect(fallbackTree.container.query((el) => el.getAttribute("data-testid") === "chat-in")).toBeDefined();
    expect(fallbackTree.container.query((el) => el.getAttribute("data-testid") === "chat-send")).toBeDefined();
    await fallbackTree.unmount();
  });
});
