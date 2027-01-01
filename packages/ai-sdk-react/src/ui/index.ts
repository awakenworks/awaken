// Optional UI bridge entry (`@awaken/ai-sdk-react/ui`).
// Structurally compatible with optional `@awaken/ui` (`>=0.26.0`, including v0.26 and v0.29).

export {
  AwakenConversationView,
  type AwakenConversationLabels,
  type AwakenConversationUiComponents,
  type AwakenConversationViewProps,
  type AwakenUiChatApprovalProps,
  type AwakenUiChatComposerProps,
  type AwakenUiChatMarkdownProps,
  type AwakenUiChatMessageProps,
  type AwakenUiChatRole,
  type AwakenUiChatThinkingProps,
  type AwakenUiReasoningBlockProps,
  type AwakenUiToolCallGroupProps,
  type AwakenUiToolCallTone,
  type AwakenUiToolCallView,
} from "./AwakenConversationView.js";

export {
  createAwakenUiConversationComponents,
  type AwakenUiAiModuleLike,
} from "./awaken-ui-preset.js";

export {
  createToolUiRegistry,
  extractToolPartView,
  resolveToolRenderer,
  type AwakenCanvasNotification,
  type AwakenToolApprovalDecision,
  type AwakenToolApprovalInfo,
  type AwakenToolOutputSubmission,
  type AwakenToolPartView,
  type AwakenToolRenderContext,
  type AwakenToolRenderer,
  type ToolRenderMode,
  type ToolUiMatcherEntry,
  type ToolUiRegistry,
} from "./tool-registry.js";
