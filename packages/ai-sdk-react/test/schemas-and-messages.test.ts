import { describe, expect, it } from "vitest";
import {
  agentMessageMetadataSchema,
  aiFieldPatchSchema,
  aiPatchProposalSchema,
  assistantTurnReadyToContinue,
  awakenDataPartSchemas,
  awakenFilePartSchema,
  committedHistoryCanReplace,
  formatAwakenFilePart,
  historyCoversReply,
  operatorDisplayMessages,
  stripBoundedContextBlock,
  type AgentUIMessage,
} from "../src/index.js";

describe("shared Zod schemas", () => {
  it("validates awakenDataPartSchemas (progress, activity, attention, receipt, awaken-file)", () => {
    expect(
      awakenDataPartSchemas.progress.parse({
        stage: "compile",
        label: "Validating configuration",
        percent: 50,
      }),
    ).toEqual({
      stage: "compile",
      label: "Validating configuration",
      percent: 50,
    });

    expect(
      awakenDataPartSchemas.activity.parse({
        kind: "tool",
        label: "Running search",
      }),
    ).toEqual({ kind: "tool", label: "Running search" });

    expect(
      awakenDataPartSchemas.attention.parse({
        severity: "warning",
        title: "Approval needed",
      }),
    ).toEqual({ severity: "warning", title: "Approval needed" });

    expect(
      awakenDataPartSchemas.receipt.parse({
        resourceType: "deployment",
        resourceId: "dep_1",
        href: "/deployments/dep_1",
      }),
    ).toEqual({
      resourceType: "deployment",
      resourceId: "dep_1",
      href: "/deployments/dep_1",
    });

    expect(
      awakenFilePartSchema.parse({
        object: "awaken.file_reference",
        fileRef: "file_0123456789abcdef0123456789abcdef",
        kind: "mounted",
        mountPath: "/mnt/session/uploads/data.csv",
        filename: "data.csv",
      }),
    ).toEqual({
      object: "awaken.file_reference",
      fileRef: "file_0123456789abcdef0123456789abcdef",
      kind: "mounted",
      mountPath: "/mnt/session/uploads/data.csv",
      filename: "data.csv",
    });
  });

  it("validates agentMessageMetadataSchema and preserves unknown loose fields", () => {
    const parsed = agentMessageMetadataSchema.parse({
      authorLabel: "Assistant",
      runId: "run_1",
      totalUsage: { inputTokens: 10, outputTokens: 20, totalTokens: 30 },
      customVendorField: "kept",
    });
    expect(parsed.authorLabel).toBe("Assistant");
    expect(parsed.totalUsage?.totalTokens).toBe(30);
    expect((parsed as Record<string, unknown>)["customVendorField"]).toBe("kept");
  });

  it("validates aiFieldPatchSchema and aiPatchProposalSchema", () => {
    const patch = aiFieldPatchSchema.parse({
      field: "title",
      label: "Title",
      before: "draft",
      after: "Production Triage Agent",
      reason: "Clarify scope",
      defaultSelected: true,
    });
    const proposal = aiPatchProposalSchema.parse({
      id: "prop_1",
      rationale: "Tighten naming and description",
      sourceLabel: "AI Proposal",
      patches: [patch],
    });
    expect(proposal.patches).toHaveLength(1);
    expect(proposal.patches[0]?.field).toBe("title");
  });
});

describe("pure message helpers", () => {
  it("formatAwakenFilePart handles receipts for mounted, image, and document deliveries", () => {
    const mountedPart = formatAwakenFilePart({
      file_id: "file_0123456789abcdef0123456789abcdef",
      resource_id: "res_1",
      mount_path: "/mnt/session/uploads/report.csv",
      media_type: "text/csv",
      filename: "report.csv",
      delivery: "mounted",
    });
    expect(mountedPart).toEqual({
      type: "data-awaken-file",
      data: {
        object: "awaken.file_reference",
        fileRef: "file_0123456789abcdef0123456789abcdef",
        kind: "mounted",
        mountPath: "/mnt/session/uploads/report.csv",
        filename: "report.csv",
      },
    });

    // Image/document receipts default to strict 3-field payload for wire compatibility
    const imagePart = formatAwakenFilePart({
      file_id: "file_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      resource_id: "res_2",
      mount_path: "/mnt/session/uploads/shot.png",
      media_type: "image/png",
      filename: "shot.png",
      delivery: "image",
    });
    expect(imagePart).toEqual({
      type: "data-awaken-file",
      data: {
        object: "awaken.file_reference",
        fileRef: "file_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        kind: "image",
      },
    });

    // Explicit camelCase input retains optional filename & mountPath
    const docPart = formatAwakenFilePart({
      fileRef: "file_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      kind: "document",
      filename: "spec.pdf",
      mountPath: "/mnt/session/uploads/spec.pdf",
    });
    expect(docPart.data.filename).toBe("spec.pdf");
    expect(docPart.data.mountPath).toBe("/mnt/session/uploads/spec.pdf");
  });

  it("stripBoundedContextBlock and operatorDisplayMessages hide only complete trailing context blocks", () => {
    const marker = "\n[[CTX]]";
    const closing = "[[/CTX]]";
    expect(
      stripBoundedContextBlock(`Fix this form${marker}{"step":2}${closing}`, marker, closing),
    ).toBe("Fix this form");
    expect(
      stripBoundedContextBlock(`Keep middle ${marker}x${closing} text`, marker, closing),
    ).toBe(`Keep middle ${marker}x${closing} text`);
    expect(
      stripBoundedContextBlock(`Unclosed ${marker}x`, marker, closing),
    ).toBe(`Unclosed ${marker}x`);

    const messages: AgentUIMessage[] = [
      {
        id: "u1",
        role: "user",
        parts: [{ type: "text", text: `Hello${marker}{"draft":1}${closing}` }],
      },
      {
        id: "u_only_ctx",
        role: "user",
        parts: [{ type: "text", text: `${marker}{"hidden":true}${closing}` }],
      },
      {
        id: "a1",
        role: "assistant",
        parts: [{ type: "text", text: `Assistant mentions ${marker}x${closing}` }],
      },
    ];
    const displayed = operatorDisplayMessages(messages, marker, closing);
    expect(displayed.map((m) => m.id)).toEqual(["u1", "a1"]);
    expect(displayed[0]?.parts[0]).toEqual({ type: "text", text: "Hello" });
    expect(displayed[1]?.parts[0]).toEqual({
      type: "text",
      text: `Assistant mentions ${marker}x${closing}`,
    });
  });

  it("historyCoversReply and committedHistoryCanReplace prevent lagging history rollbacks", () => {
    const user: AgentUIMessage = {
      id: "u1",
      role: "user",
      parts: [{ type: "text", text: "Create deployment" }],
    };
    const streamedReply: AgentUIMessage = {
      id: "a_stream_temp",
      role: "assistant",
      parts: [
        { type: "step-start" },
        { type: "text", text: "Drafted deployment.", state: "done" },
      ],
    };
    const laggingHistory: AgentUIMessage[] = [user];
    const coveredHistory: AgentUIMessage[] = [
      user,
      {
        id: "a_committed_1",
        role: "assistant",
        parts: [{ type: "text", text: "Drafted deployment." }],
      },
    ];

    expect(historyCoversReply(laggingHistory, streamedReply, "u1")).toBe(false);
    expect(historyCoversReply(coveredHistory, streamedReply, "u1")).toBe(true);
    expect(committedHistoryCanReplace([user, streamedReply], laggingHistory)).toBe(false);
    expect(committedHistoryCanReplace([user, streamedReply], coveredHistory)).toBe(true);
  });

  it("assistantTurnReadyToContinue detects answered providerExecuted approvals and browser tools", () => {
    const approvalPending: AgentUIMessage = {
      id: "a1",
      role: "assistant",
      parts: [
        {
          type: "tool-deploy",
          toolCallId: "tc_1",
          state: "approval-requested",
          input: { env: "prod" },
          providerExecuted: true,
          approval: { id: "tc_1" },
        },
      ],
    };
    const approvalAnswered: AgentUIMessage = {
      id: "a1",
      role: "assistant",
      parts: [
        {
          type: "tool-deploy",
          toolCallId: "tc_1",
          state: "approval-responded",
          input: { env: "prod" },
          providerExecuted: true,
          approval: { id: "tc_1", approved: true },
        },
      ],
    };

    expect(
      assistantTurnReadyToContinue({ messages: [approvalPending] }),
    ).toBe(false);
    expect(
      assistantTurnReadyToContinue({ messages: [approvalAnswered] }),
    ).toBe(true);
    expect(
      assistantTurnReadyToContinue({
        messages: [approvalAnswered],
        allowApprovals: false,
      }),
    ).toBe(false);
  });
});
