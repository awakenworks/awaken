// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Inline prompt dispatches an authoring request to the existing Console Assistant; drafts stay unpublished until explicit operator review.
import { useEffect, useState } from "react";
import { Sparkles } from "@awaken/ui/icons";
import { Button } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { AgentConfig } from "../../lib/api/types";
import {
  AGENT_DRAFT_CHANGED_EVENT,
  ASSISTANT_REQUEST_EVENT,
  ASSISTANT_SETTLED_EVENT,
  wrapConsoleContextMessage,
  type AgentDraftChangedDetail,
  type AssistantSettledDetail,
} from "../../lib/assistant-events";
import { Pill, TextAreaField } from "../ui";
import { BLANK_AGENT_CONFIG } from "./AgentEditorChrome";

export function buildNewAgentDraftPrompt(description: string, config: AgentConfig): string {
  const hints: Record<string, string> = {};
  if (config.id.trim()) hints.id = config.id.trim();
  if (config.name?.trim()) hints.name = config.name.trim();
  if (config.description?.trim()) hints.description = config.description.trim();
  const system = config.system?.trim() ?? "";
  if (system && system !== (BLANK_AGENT_CONFIG.system ?? "").trim()) {
    hints.instructions = system;
  }
  const machineLines = [
    "Draft a new unpublished Agent configuration to auto-fill this Create Agent form.",
    "Call admin_get_platform_capabilities first so every tool, plugin, skill, and resource id is valid, then call admin_draft_agent once (and fix any validation issues with admin_patch_agent + admin_validate_agent). Never publish.",
  ];
  if (Object.keys(hints).length > 0) {
    machineLines.push(`Current operator-entered hints (preserve intent): ${JSON.stringify(hints)}`);
  }
  return wrapConsoleContextMessage(description.trim(), machineLines.join("\n"));
}

export default function AgentPromptDraftBar({
  workspaceId,
  config,
  disabled = false,
}: {
  readonly workspaceId: string;
  readonly config: AgentConfig;
  readonly disabled?: boolean;
}) {
  useTranslationUpdates();
  const [description, setDescription] = useState("");
  const [drafting, setDrafting] = useState(false);

  useEffect(() => {
    const onDraftChanged = (event: Event) => {
      const detail = (event as CustomEvent<AgentDraftChangedDetail>).detail;
      if (detail?.workspaceId === workspaceId && detail.tool === "admin_draft_agent") {
        setDrafting(false);
      }
    };
    const onSettled = (event: Event) => {
      const detail = (event as CustomEvent<AssistantSettledDetail>).detail;
      if (detail?.workspaceId === workspaceId) setDrafting(false);
    };
    window.addEventListener(AGENT_DRAFT_CHANGED_EVENT, onDraftChanged);
    window.addEventListener(ASSISTANT_SETTLED_EVENT, onSettled);
    return () => {
      window.removeEventListener(AGENT_DRAFT_CHANGED_EVENT, onDraftChanged);
      window.removeEventListener(ASSISTANT_SETTLED_EVENT, onSettled);
    };
  }, [workspaceId]);

  const submit = () => {
    if (!description.trim() || disabled || drafting) return;
    setDrafting(true);
    window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, {
      detail: {
        requestId: `agent-draft-${Date.now()}`,
        message: buildNewAgentDraftPrompt(description, config),
      },
    }));
  };

  return (
    <div className="nl-autofill-box" style={{ marginBottom: 12 }}>
      <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 8 }}>
        <strong className="row" style={{ gap: 6, fontSize: 13 }}>
          <Sparkles /> {uiText("Describe this Agent to auto-fill")}
        </strong>
        {drafting ? <Pill tone="agent">{uiText("Drafting with Assistant…")}</Pill> : null}
      </div>
      <TextAreaField
        rows={2}
        value={description}
        disabled={disabled}
        onChange={(event) => setDescription(event.target.value)}
        placeholder={uiText("e.g. A release review Agent that checks changelogs, flags breaking changes, and summarizes risks.")}
      />
      <div className="row" style={{ justifyContent: "space-between", alignItems: "center", gap: 8 }}>
        <span className="mut" style={{ fontSize: 12 }}>
          {uiText("Generates a validated unpublished draft right in this editor. Manual edits are preserved.")}
        </span>
        <Button
          type="button"
          variant="secondary"
          disabled={disabled || drafting || !description.trim()}
          onClick={submit}
        >
          <Sparkles /> {uiText("Auto-fill with Assistant")}
        </Button>
      </div>
    </div>
  );
}
