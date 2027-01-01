import { ChatThinking } from "@awaken/ui/ai";
import { text as uiText } from "../../i18n";
import type { SessionEvent } from "../../lib/api/types";

function extractThinkingText(event: SessionEvent): string {
  if ("thinking" in event && typeof event.thinking === "string") {
    return event.thinking;
  }
  if ("content" in event && Array.isArray(event.content)) {
    return event.content
      .map((block) => (block && typeof block === "object" && "text" in block && typeof block.text === "string" ? block.text : ""))
      .filter(Boolean)
      .join("\n");
  }
  return "";
}

export function CommittedThinking({ event }: { event: SessionEvent }) {
  const thinkingText = extractThinkingText(event);
  if (!thinkingText.trim()) return null;
  return (
    <details className="transcript-thinking" style={{ fontSize: 12, margin: "4px 0" }}>
      <summary className="mut" style={{ cursor: "pointer" }}>{uiText("Thinking")}</summary>
      <div className="mut" dir="auto" style={{ whiteSpace: "pre-wrap", paddingTop: 4 }}>{thinkingText}</div>
    </details>
  );
}

export function LiveThinkingIndicator() {
  return (
    <ChatThinking
      className="agent-thinking"
      label={uiText("Thinking…")}
      formatElapsed={(seconds) => `${seconds}s`}
    />
  );
}
