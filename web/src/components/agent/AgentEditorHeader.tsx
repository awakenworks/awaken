// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: Header actions initiate Agent publication mutations; the browser is an unproved effect
// @formal reason: adapter.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ArrowLeft, Check, Play, Sparkles } from "@awaken/ui/icons";
import { Button } from "@awaken/ui/core";
import AgentIntegrationLink from "./AgentIntegrationLink";
import { ASSISTANT_REQUEST_EVENT } from "../../lib/assistant-events";
import { Pill, TechnicalId } from "../ui";
import { entityDisplayName, identifierLabel } from "../../lib/presentation";
import type { AgentConfig, InputBinding } from "../../lib/api/types";
import type { ReviewStatus } from "./useAgentDraftReview";
import { AgentCreatedSessionNotice } from "./AgentEditorChrome";

export default function AgentEditorHeader({
  id,
  name,
  isNew,
  dirty,
  createdSession,
  status,
  canSave,
  canPublish,
  publishBlockedReason,
  validatePending,
  savePending,
  publishPending,
  onBack,
  onSave,
  onPublish,
  onTest,
  assistantAvailable = false,
  blockers = [],
  integration,
  publishedVersion,
}: {
  id: string;
  name?: string | null;
  isNew: boolean;
  dirty: boolean;
  createdSession?: string;
  status: ReviewStatus;
  canSave: boolean;
  canPublish: boolean;
  publishBlockedReason?: string;
  validatePending: boolean;
  savePending: boolean;
  publishPending: boolean;
  onBack: () => void;
  onSave: () => void;
  onPublish: () => void;
  onTest?: () => void;
  assistantAvailable?: boolean;
  /** Context-panel rows that need attention, named in the subtitle. */
  blockers?: readonly string[];
  integration?: {
    environmentId?: string;
    config?: Partial<AgentConfig>;
    resources?: readonly InputBinding[];
    samplePrompt?: string;
  };
  publishedVersion?: number;
}) {
  useTranslationUpdates();
  const busy = savePending || validatePending || publishPending || ["saving", "validating", "fixing"].includes(status);
  return (
    <><div className="agent-editor-header">
      <span className="agent-editor-header__title">
        <Button variant="ghost" style={{ height: 26 }} onClick={onBack}><ArrowLeft /> {uiText("Agents")}</Button>
        <span className="row">
          <h1 className="entity-title">
            {(isNew ? uiText("Create Agent") : entityDisplayName(name, identifierLabel(id)))}
          </h1>
          {!isNew && <TechnicalId value={id} />}
          {publishedVersion != null && (
            <Pill tone="ok" title={uiText("Published version")}>
              <Check /> {uiText("Published v{value0}", { values: { value0: publishedVersion } })}
            </Pill>
          )}
          {(integration?.config?.metadata?.["git.commit"] || integration?.config?.metadata?.managed_by) && (
            <Pill
              tone="info"
              title={uiText("Tagged via metadata from an external push. Online edits remain allowed and increment the version.")}
            >
              {integration.config.metadata["git.commit"]
                ? `Commit · ${integration.config.metadata["git.commit"].slice(0, 7)}`
                : integration.config.metadata.managed_by}
            </Pill>
          )}
        </span>
        <span className="row agent-editor-header__status">
          {blockers.length > 0
            ? <span className="agent-editor-header__blockers">{uiText("{value0} left: {value1}", { values: { value0: blockers.length, value1: blockers.join(", ") } })}</span>
            : status === "ready" ? <Pill tone="ok"><Check /> {uiText("Draft checked")}</Pill> : null}
          {dirty && <Pill tone="warn">{uiText("unsaved")}</Pill>}
          {dirty && <Button variant="ghost" disabled={!canSave || savePending} onClick={onSave} title={uiText("Optional: keep this draft for later")}>{uiText("Save draft")}</Button>}
          {status === "saving" && <Pill tone="neutral">{uiText("Saving draft…")}</Pill>}
          {status === "validating" && <Pill tone="agent">{uiText("Validating…")}</Pill>}
          {status === "fixing" && <Pill tone="agent"><Sparkles /> {uiText("Agent is fixing the draft…")}</Pill>}
          {status === "needs_input" && <Pill tone="warn">{uiText("Needs input")}</Pill>}
          {canSave && !canPublish && <Pill tone="warn" title={publishBlockedReason}>{uiText("Publication blocked")}</Pill>}
        </span>
      </span>
      <span className="row agent-editor-header__actions">
        {integration ? (
          <AgentIntegrationLink
            id={id}
            name={name}
            isNew={isNew}
            dirty={dirty}
            environmentId={integration.environmentId}
            config={integration.config}
            resources={integration.resources}
            samplePrompt={integration.samplePrompt}
            onPublish={canPublish ? onPublish : undefined}
          />
        ) : null}
        {assistantAvailable ? <Button variant={isNew && !dirty ? "primary" : "secondary"} disabled={busy} onClick={() => window.dispatchEvent(new CustomEvent(ASSISTANT_REQUEST_EVENT, { detail: { requestId: crypto.randomUUID() } }))}><Sparkles /> {uiText(isNew ? "Create with Assistant" : "Ask Console Assistant")}</Button> : null}
        {onTest ? <Button variant="secondary" onClick={onTest}><Play /> {uiText("Try run")}</Button> : null}
        <Button
          variant={isNew && !dirty && assistantAvailable ? "secondary" : "primary"}
          disabled={!canPublish || publishPending || busy}
          title={publishBlockedReason ?? uiText("Saves and checks the draft, then shows the exact changes before publishing")}
          onClick={onPublish}
        >
          {uiText("Publish")}
        </Button>
      </span>
    </div>
    {createdSession ? <AgentCreatedSessionNotice href={createdSession} /> : null}</>
  );
}
