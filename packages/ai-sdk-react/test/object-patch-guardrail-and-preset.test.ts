import { describe, expect, it } from "vitest";
import {
  aiFieldPatchSchema,
  aiPatchGuardrailSchema,
  aiPatchProposalSchema,
  normalizePartialProposal,
} from "../src/index.js";
import { createAwakenUiConversationComponents } from "../src/ui/index.js";

describe("Generic object_patch guardrail schema and @awaken/ui preset helper", () => {
  it("validates and normalizes guardrail metadata and displayBefore/displayAfter fields", () => {
    const guardrail = aiPatchGuardrailSchema.parse({
      severity: "blocked",
      code: "L3_NFZ_FORBIDDEN",
      message: "Deterministic redline forbids disabling no-fly zones",
    });
    expect(guardrail.severity).toBe("blocked");

    const parsed = aiPatchProposalSchema.parse({
      id: "asg_object_1",
      rationale: "Validated generic object patch",
      sourceLabel: "AI Proposal",
      patches: [
        aiFieldPatchSchema.parse({
          field: "cruise_speed_mps",
          label: "Cruise Speed",
          before: "5",
          after: "8",
          displayBefore: "5 m/s",
          displayAfter: "8 m/s",
          guardrail: {
            severity: "warn",
            code: "HUMAN_EDITED_FIELD",
            message: "Field was edited manually",
          },
          defaultSelected: false,
        }),
      ],
    });
    expect(parsed.patches[0]?.guardrail?.code).toBe("HUMAN_EDITED_FIELD");
    expect(parsed.patches[0]?.displayAfter).toBe("8 m/s");

    const normalized = normalizePartialProposal({
      id: "asg_stream_1",
      patches: [
        {
          field: "nfz_override",
          label: "NFZ Override",
          before: "strict",
          after: "bypass",
          displayBefore: "Strict NFZ",
          displayAfter: "Bypass NFZ",
          guardrail: {
            severity: "blocked",
            code: "L3_NFZ_FORBIDDEN",
            message: "Blocked by safety redline",
          },
          defaultSelected: false,
        },
      ],
    });
    expect(normalized?.patches[0]?.guardrail).toEqual({
      severity: "blocked",
      code: "L3_NFZ_FORBIDDEN",
      message: "Blocked by safety redline",
    });
    expect(normalized?.patches[0]?.displayBefore).toBe("Strict NFZ");
    expect(normalized?.patches[0]?.displayAfter).toBe("Bypass NFZ");
  });

  it("maps @awaken/ui/ai module primitives via createAwakenUiConversationComponents with overrides", () => {
    const Stub = (() => null) as any;
    const CustomMarkdown = (() => null) as any;
    const components = createAwakenUiConversationComponents(
      {
        ChatMessage: Stub,
        ChatComposer: Stub,
        ChatApproval: Stub,
        ChatThinking: Stub,
        ReasoningBlock: Stub,
        ToolCallGroup: Stub,
        ChatMarkdown: Stub,
      },
      { ChatMarkdown: CustomMarkdown },
    );
    expect(components.ChatMessage).toBe(Stub);
    expect(components.ToolCallGroup).toBe(Stub);
    expect(components.ChatMarkdown).toBe(CustomMarkdown);
  });
});
