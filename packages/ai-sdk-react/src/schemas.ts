import type { UIMessage } from "ai";
import { z } from "zod";

export const tokenUsageSchema = z
  .object({
    inputTokens: z.number().nonnegative(),
    outputTokens: z.number().nonnegative(),
    totalTokens: z.number().nonnegative(),
  })
  .loose();

export type TokenUsage = z.infer<typeof tokenUsageSchema>;

/** Metadata Awaken may attach to the standard AI SDK message boundary. */
export const agentMessageMetadataSchema = z
  .object({
    authorLabel: z.string().optional(),
    createdAt: z.string().optional(),
    runId: z.string().optional(),
    finishReason: z.string().optional(),
    totalUsage: tokenUsageSchema.optional(),
  })
  .loose();

export type AgentMessageMetadata = z.infer<typeof agentMessageMetadataSchema>;

export const awakenFileKindSchema = z.enum(["image", "document", "mounted"]);
export type AwakenFileKind = z.infer<typeof awakenFileKindSchema>;

/**
 * Awaken typed file reference payload carried by `data-awaken-file` parts.
 * Supports LLM-direct images/documents as well as sandbox-mounted tool inputs
 * (`kind: "mounted"` with `mountPath` and `filename`).
 */
export const awakenFilePartSchema = z.object({
  object: z.literal("awaken.file_reference"),
  fileRef: z.string().min(1),
  kind: awakenFileKindSchema,
  mountPath: z.string().min(1).optional(),
  filename: z.string().min(1).optional(),
  mediaType: z.string().min(1).optional(),
});

export type AwakenFileReference = z.infer<typeof awakenFilePartSchema>;

export interface AwakenFileDataUIPart {
  readonly type: "data-awaken-file";
  readonly data: AwakenFileReference;
}

export const awakenDataPartSchemas = {
  progress: z.object({
    stage: z.string(),
    label: z.string(),
    percent: z.number().min(0).max(100).optional(),
  }),
  activity: z.object({
    kind: z.string(),
    label: z.string(),
  }),
  attention: z.object({
    severity: z.enum(["info", "warning", "critical"]),
    title: z.string(),
    description: z.string().optional(),
  }),
  receipt: z.object({
    resourceType: z.string(),
    resourceId: z.string(),
    href: z.string().optional(),
  }),
  "awaken-file": awakenFilePartSchema,
} as const;

export type AwakenDataParts = {
  readonly [NAME in keyof typeof awakenDataPartSchemas]: z.infer<
    (typeof awakenDataPartSchemas)[NAME]
  >;
};

/** Awaken tool names are publication-defined; the wire remains typed per part. */
export type AwakenTools = Record<
  string,
  {
    readonly input: unknown;
    readonly output: unknown;
  }
>;

export type AgentUIMessage = UIMessage<
  AgentMessageMetadata,
  AwakenDataParts,
  AwakenTools
>;

export type AwakenTransientActivity =
  | AwakenDataParts["progress"]
  | AwakenDataParts["activity"];

export const aiPatchGuardrailSeveritySchema = z.enum(["ok", "warn", "blocked"]);
export type AiPatchGuardrailSeverity = z.infer<typeof aiPatchGuardrailSeveritySchema>;

export const aiPatchGuardrailSchema = z.object({
  severity: aiPatchGuardrailSeveritySchema,
  message: z.string().min(1),
  code: z.string().optional(),
});

export interface AiPatchGuardrail {
  readonly severity: AiPatchGuardrailSeverity;
  readonly message: string;
  readonly code?: string;
}

/** Single-field patch item aligned with `@awaken/ui/pure` `AiFieldPatch`. */
export const aiFieldPatchSchema = z.object({
  field: z.string().min(1),
  label: z.string().min(1),
  before: z.string(),
  after: z.string(),
  displayBefore: z.string().optional(),
  displayAfter: z.string().optional(),
  reason: z.string().optional(),
  guardrail: aiPatchGuardrailSchema.optional(),
  defaultSelected: z.boolean().optional(),
});

export interface AiFieldPatch<TKey extends string = string> {
  readonly field: TKey;
  readonly label: string;
  readonly before: string;
  readonly after: string;
  readonly displayBefore?: string;
  readonly displayAfter?: string;
  readonly reason?: string;
  readonly guardrail?: AiPatchGuardrail;
  readonly defaultSelected?: boolean;
}

/** Multi-field proposal payload aligned with `@awaken/ui/pure` `AiPatchProposal`. */
export const aiPatchProposalSchema = z.object({
  id: z.string().min(1),
  rationale: z.string().optional(),
  sourceLabel: z.string().optional(),
  patches: z.array(aiFieldPatchSchema),
});

export interface AiPatchProposal<TKey extends string = string> {
  readonly id: string;
  readonly rationale?: string;
  readonly sourceLabel?: string;
  readonly patches: readonly AiFieldPatch<TKey>[];
}
