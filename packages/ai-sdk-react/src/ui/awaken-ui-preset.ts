import type { AwakenConversationUiComponents } from "./AwakenConversationView.js";

/**
 * Minimal structural subset of `@awaken/ui/ai` needed to build a turnkey
 * `AwakenConversationUiComponents` adapter without hand-wiring each prop.
 */
export type AwakenUiAiModuleLike = Partial<AwakenConversationUiComponents>;

/**
 * Turnkey preset helper that binds `@awaken/ui/ai` primitives directly into
 * `AwakenConversationView`'s `components` prop with optional per-slot overrides.
 */
export function createAwakenUiConversationComponents(
  ui: AwakenUiAiModuleLike,
  overrides: Partial<AwakenConversationUiComponents> = {},
): AwakenConversationUiComponents {
  const chatMessage = overrides.ChatMessage ?? ui.ChatMessage;
  const chatComposer = overrides.ChatComposer ?? ui.ChatComposer;
  const chatApproval = overrides.ChatApproval ?? ui.ChatApproval;
  const chatThinking = overrides.ChatThinking ?? ui.ChatThinking;
  const reasoningBlock = overrides.ReasoningBlock ?? ui.ReasoningBlock;
  const toolCallGroup = overrides.ToolCallGroup ?? ui.ToolCallGroup;
  const chatMarkdown = overrides.ChatMarkdown ?? ui.ChatMarkdown;

  return {
    ...(chatMessage !== undefined ? { ChatMessage: chatMessage } : {}),
    ...(chatComposer !== undefined ? { ChatComposer: chatComposer } : {}),
    ...(chatApproval !== undefined ? { ChatApproval: chatApproval } : {}),
    ...(chatThinking !== undefined ? { ChatThinking: chatThinking } : {}),
    ...(reasoningBlock !== undefined ? { ReasoningBlock: reasoningBlock } : {}),
    ...(toolCallGroup !== undefined ? { ToolCallGroup: toolCallGroup } : {}),
    ...(chatMarkdown !== undefined ? { ChatMarkdown: chatMarkdown } : {}),
  };
}
