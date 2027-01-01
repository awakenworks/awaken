import { describe, expect, it } from "vitest";
import { CONSOLE_CONTEXT_END, CONSOLE_CONTEXT_START } from "../../lib/assistant-events";
import { operatorMessageText } from "../session/Transcript";
import { BLANK_AGENT_CONFIG } from "./AgentEditorChrome";
import { buildNewAgentDraftPrompt } from "./AgentPromptDraftBar";

describe("buildNewAgentDraftPrompt", () => {
  it("puts operator text first, wraps machine instructions in <console-context>, and preserves hints", () => {
    const prompt = buildNewAgentDraftPrompt("Build a changelog reviewer.", {
      ...BLANK_AGENT_CONFIG,
      id: "changelog-bot",
      name: "Changelog Bot",
    });
    expect(prompt.startsWith("Build a changelog reviewer.")).toBe(true);
    expect(prompt).toContain(CONSOLE_CONTEXT_START);
    expect(prompt).toContain(CONSOLE_CONTEXT_END);
    expect(prompt).toContain("admin_get_platform_capabilities");
    expect(prompt).toContain("admin_draft_agent");
    expect(prompt).toContain("Never publish");
    expect(prompt).toContain("changelog-bot");
    expect(prompt).toContain("Changelog Bot");
    expect(operatorMessageText(prompt, true)).toBe("Build a changelog reviewer.");
  });

  it("omits operator hints block when the form is blank", () => {
    const prompt = buildNewAgentDraftPrompt("Draft a triage assistant.", BLANK_AGENT_CONFIG);
    expect(prompt).not.toContain("Current operator-entered hints");
    expect(prompt.startsWith("Draft a triage assistant.")).toBe(true);
    expect(operatorMessageText(prompt, true)).toBe("Draft a triage assistant.");
  });
});
