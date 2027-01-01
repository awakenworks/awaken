// @formal surface requirement=product.admin_tools.private_registry
// @formal reason: Presentational cards and conversation stream view for the Console Assistant.
import { useMemo, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { useNavigate } from "react-router";
import { Button, Card, InlineNotice, Skeleton } from "@awaken/ui/core";
import { ArrowRight, Info } from "@awaken/ui/icons";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { agentToolPolicyLabel } from "../../lib/agent-toolsets";
import { agentConfigQuery, ws } from "../../lib/api/client";
import type { Session, SessionEvent } from "../../lib/api/types";
import {
  assistantDeploymentProposal,
  assistantDraftChange,
  assistantSkillProposal,
} from "../../lib/assistant-events";
import type { AssistantSurfaceContext } from "../../lib/assistant-guidance";
import { useSessionLog } from "../../lib/useSessionLog";
import ApiProblemNotice from "../app/ApiProblemNotice";
import DeploymentPreviewCard from "../deployment/DeploymentPreviewCard";
import { TranscriptView } from "../session/Transcript";
import { Pill } from "../ui";

/** Reads the current persisted draft after a committed authoring result, with
 * a link to the same editor. Another writer can advance this read; it is not
 * an exact configuration snapshot of that tool operation. */
export function DraftCard({ id, wsId, sid }: { id: string; wsId: string; sid: string }) {
  useTranslationUpdates();
  const nav = useNavigate();
  const cfg = useQuery({
    ...agentConfigQuery(wsId, id),
  });
  const c = cfg.data;
  if (cfg.isLoading) return <Skeleton height={50} />;
  if (cfg.error) return <ApiProblemNotice error={cfg.error} actions={<Button variant="ghost" onClick={() => void cfg.refetch()}>{uiText("Retry")}</Button>} />;
  if (!c) return null;
  const overrides = c.tool_overrides?.length ?? 0;
  const plugins = c.plugins ?? [];
  const unpublished = !c.published;
  return (
    <Card className="assistant-draft-card" style={{ padding: "10px 12px", display: "grid", minWidth: 0, gap: 6 }}>
      <strong style={{ overflowWrap: "anywhere" }}>{c.name || id}</strong>
      <span className="mut" style={{ fontSize: 12 }}>
        {agentToolPolicyLabel(c.tools ?? [])}
        {overrides > 0 && ` · ${overrides} ${uiText("overrides")}`}
        {plugins.length > 0 && ` · ${plugins.join(", ")}`}
        {unpublished && ` · ${uiText("draft")}`}
      </span>
      <Button
        variant="ghost"
        style={{ justifySelf: "start", minBlockSize: 44 }}
        onClick={() => nav(`/w/${encodeURIComponent(wsId)}/agents/${encodeURIComponent(id)}?${new URLSearchParams({ view: "review", assistant_session: sid })}`)}
      >
        {uiText("Open in editor")} <ArrowRight />
      </Button>
    </Card>
  );
}

export function AssistantConversation({
  sid,
  wsId,
  sessionStatus,
  placeholder,
  contextPrefix,
  autoMessage,
  onRunSettled,
  onToolComplete,
  compact,
}: {
  sid: string;
  wsId: string;
  sessionStatus?: Session["status"];
  placeholder: string;
  contextPrefix: string;
  autoMessage?: { id: string; text: string };
  onRunSettled?: () => void;
  onToolComplete: (tool: SessionEvent, result: SessionEvent) => void;
  compact: boolean;
}) {
  useTranslationUpdates();
  const nav = useNavigate();
  const base = ws(`/v1/sessions/${sid}`);
  const sessionLog = useSessionLog(base, ["assistant-events", sid], {
    sessionStatus,
    live: true,
    followLive: true,
  });

  // Render each drafted Agent's review card inline directly beneath the latest
  // tool call (or tool group) that authored or patched that Agent.
  const latestDraftCallByAgentId = useMemo(() => {
    const map = new Map<string, string>();
    for (const event of sessionLog.log) {
      const change = assistantDraftChange(event, sessionLog.results.get(event.id));
      if (change) map.set(change.id, event.id);
    }
    return map;
  }, [sessionLog.log, sessionLog.results]);

  const renderToolArtifact = (tool: SessionEvent, result: SessionEvent | undefined): ReactNode => {
    const skillProposal = assistantSkillProposal(tool, result);
    if (skillProposal) {
      return (
        <Card className="assistant-draft-card ui-stack">
          <strong>{skillProposal.displayTitle || uiText("Skill candidate")}</strong>
          <span className="mut">{uiText("Not saved or tested. Review the complete file set before saving a version.")}</span>
          <Button onClick={() => nav(`/w/${encodeURIComponent(wsId)}/skills?${new URLSearchParams({ assistant_session: sid, skill_proposal: tool.id })}`)}>
            {uiText("Review Skill files")} <ArrowRight />
          </Button>
        </Card>
      );
    }
    const deploymentProposal = assistantDeploymentProposal(tool, result);
    if (deploymentProposal) {
      return (
        <DeploymentPreviewCard
          wsId={wsId}
          sid={sid}
          callId={tool.id}
          proposal={deploymentProposal}
        />
      );
    }
    const draftChange = assistantDraftChange(tool, result);
    if (draftChange && latestDraftCallByAgentId.get(draftChange.id) === tool.id) {
      return <DraftCard id={draftChange.id} wsId={wsId} sid={sid} />;
    }
    return null;
  };

  return (
    <TranscriptView
      key={sid}
      inputBase={base}
      sessionLog={sessionLog}
      placeholder={placeholder}
      composerLabel={uiText("Message to Assistant")}
      compactMessages={compact}
      contextPrefix={contextPrefix}
      autoMessage={autoMessage}
      onRunSettled={onRunSettled}
      onToolComplete={onToolComplete}
      renderToolArtifact={renderToolArtifact}
    />
  );
}

/** No credentialed model → the assistant can't run. Say so and point to Models. */
export function NoModel({ wsId, onManageModels }: { wsId: string; onManageModels?: () => void }) {
  useTranslationUpdates();
  return (
    <InlineNotice
      tone="neutral"
      className="assistant-prerequisite"
      icon={<Info />}
      actions={
        <>
          <Button variant="ghost" onClick={onManageModels ?? (() => window.open(`/w/${encodeURIComponent(wsId)}/models`, "_blank", "noopener,noreferrer"))}>
            {onManageModels ? uiText("Go to Models") : uiText("Open Models in a new tab")} <ArrowRight />
          </Button>
        </>
      }
    >
      <span className="assistant-prerequisite-copy">
        {uiText("The Assistant needs a model. Open Models to select an available source or restore access.")}
      </span>
    </InlineNotice>
  );
}

export function AssistantGuide({
  context,
  targetAgentId,
  disabled,
  onPrompt,
  compact,
  started,
}: {
  context: AssistantSurfaceContext;
  targetAgentId?: string;
  disabled: boolean;
  onPrompt: (text: string) => void;
  compact: boolean;
  started: boolean;
}) {
  useTranslationUpdates();
  return (
    <div className="assistant-guide">
      <details open={!compact}>
      <summary>{uiText("Assistant scope and limits")}</summary>
      <div className="assistant-scope">
        <span>
          <strong>{uiText("Ask any Console question")}</strong>
          <small>{uiText("The current page and Workspace are included automatically.")}</small>
        </span>
        <span>
          <strong>{uiText("Complete supported setup")}</strong>
          <small>{uiText("Draft Agents, create Environments, and propose Skills from plain language.")}</small>
        </span>
        <span>
          <strong>{uiText("Review before activation")}</strong>
          <small>{uiText("The Assistant never publishes Agents or reveals stored credentials.")}</small>
        </span>
      </div>
      </details>
      <div className="assistant-current-context">
        <span className="mut">{uiText("Current context")}</span>
        <Pill tone="agent">{targetAgentId || context.label}</Pill>
        {targetAgentId && <span className="mut">{uiText("changes apply to this draft")}</span>}
      </div>
      <details open={!compact || !started}>
      <summary>{uiText("Suggested questions")}</summary>
      <div className="assistant-suggestions" role="list" aria-label={uiText("Suggested questions")}>
        {context.suggestions.map((suggestion) => (
          <span role="listitem" key={suggestion}>
            <Button variant="ghost" disabled={disabled} onClick={() => onPrompt(suggestion)}>
              {suggestion}
            </Button>
          </span>
        ))}
      </div>
      </details>
    </div>
  );
}
