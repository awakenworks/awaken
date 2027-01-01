# `@awaken/ai-sdk-react`

Vercel AI SDK (`ai@^7` + `@ai-sdk/react@^4`) adapter hooks, wire schemas, and optional UI bridge for Awaken.

## Entrypoints

- `@awaken/ai-sdk-react` (`"."`): Zero `@awaken/ui` dependency. Exports shared Zod schemas (`awakenDataPartSchemas`, `agentMessageMetadataSchema`, `awakenFilePartSchema`, `aiFieldPatchSchema`, `aiPatchProposalSchema`), pure message helpers (`historyCoversReply`, `stripBoundedContextBlock`, `operatorDisplayMessages`, `formatAwakenFilePart`), and React hooks (`useAwakenChat`, `useAwakenObjectPatch`, `useAwakenDraftPainter`, `useAwakenAttachments`).
- `@awaken/ai-sdk-react/ui` (`"./ui"`): Optional protocol-to-UI bridge exporting `ToolUiRegistry` helpers and `<AwakenConversationView />`, structurally typed for optional `@awaken/ui` (`>=0.26.0`) primitives with accessible HTML fallbacks.
