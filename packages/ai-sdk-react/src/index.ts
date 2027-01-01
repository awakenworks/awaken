// Main entry (`@awaken/ai-sdk-react`) — zero `@awaken/ui` dependency.

export {
  agentMessageMetadataSchema,
  aiFieldPatchSchema,
  aiPatchGuardrailSchema,
  aiPatchGuardrailSeveritySchema,
  aiPatchProposalSchema,
  awakenDataPartSchemas,
  awakenFileKindSchema,
  awakenFilePartSchema,
  tokenUsageSchema,
  type AgentMessageMetadata,
  type AgentUIMessage,
  type AiFieldPatch,
  type AiPatchGuardrail,
  type AiPatchGuardrailSeverity,
  type AiPatchProposal,
  type AwakenDataParts,
  type AwakenFileDataUIPart,
  type AwakenFileKind,
  type AwakenFileReference,
  type AwakenTools,
  type AwakenTransientActivity,
  type TokenUsage,
} from "./schemas.js";

export {
  assistantTurnReadyToContinue,
  committedHistoryCanReplace,
  formatAwakenFilePart,
  historyCoversReply,
  operatorDisplayMessages,
  stripBoundedContextBlock,
  type FormatAwakenFilePartInput,
  type FormatAwakenFilePartOptions,
} from "./messages.js";

export {
  AWAKEN_CHAT_STREAM_THROTTLE_MS,
  useAwakenChat,
  type AwakenChatContextMarkers,
  type AwakenChatHistoryStatus,
  type AwakenChatTransportConfig,
  type UseAwakenChatOptions,
  type UseAwakenChatResult,
} from "./useAwakenChat.js";

export {
  DEFAULT_AWAKEN_ASSIST_SUGGEST_API,
  normalizePartialProposal,
  useAwakenObjectPatch,
  type AwakenObjectPatchRequest,
  type UseAwakenObjectPatchOptions,
  type UseAwakenObjectPatchResult,
} from "./useAwakenObjectPatch.js";

export {
  latestDraftPart,
  latestToolDraft,
  unwrapDraftToolInput,
  unwrapDraftToolOutput,
  useAwakenDraftPainter,
  type DraftPainterMeta,
  type DraftToolMatch,
  type DraftToolMatcher,
  type UseAwakenDraftPainterOptions,
} from "./useAwakenDraftPainter.js";

export {
  matchesAcceptList,
  useAwakenAttachments,
  type AwakenAttachmentPart,
  type CustomAttachmentUploadOptions,
  type PreparedAttachmentsBatch,
  type QueuedAttachment,
  type QueuedAttachmentStatus,
  type TranscribeAudioOptions,
  type UseAwakenAttachmentsOptions,
  type UseAwakenAttachmentsResult,
} from "./useAwakenAttachments.js";
