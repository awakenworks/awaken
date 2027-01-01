// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: This panel gathers an explicit publish-and-run intent for the original controller.
import { ArrowRight, Check, Circle, Info } from "@awaken/ui/icons";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import type { AgentConfig } from "../../lib/api/types";
import { outcomeDraftComplete } from "../../lib/session-outcome";
import VaultPicker from "../session/VaultPicker";
import OutcomeFields from "../session/OutcomeFields";
import { TextAreaField } from "../ui";
import type { AgentStarterDraft } from "./useAgentStarterDraft";
import type { QuickRunIntent } from "./AgentPublicationModals";

export interface AgentFirstRunProps {
  config: AgentConfig;
  draft: AgentStarterDraft;
  canRun: boolean;
  pending: boolean;
  vaultIds: string[];
  onVaultIdsChange: (ids: string[]) => void;
  onReviewRun: (intent: QuickRunIntent) => void;
  onConfigure?: () => void;
}

export default function AgentFirstRunPanel({ config, draft, canRun, pending, vaultIds, onVaultIdsChange,
  onReviewRun, onConfigure, environmentId, environmentAvailable }: AgentFirstRunProps & { environmentId: string; environmentAvailable: boolean }) {
  useTranslationUpdates();
  const outcomeReady = !draft.outcomeEnabled || outcomeDraftComplete(draft.outcomeDraft);
  const readiness = [
    { label: uiText("Name"), ready: Boolean(config.name?.trim()) },
    { label: uiText("Stable Agent ID"), ready: Boolean(config.id.trim()) },
    { label: uiText("Draft configuration"), ready: canRun },
    { label: uiText("Environment"), ready: environmentAvailable },
    { label: uiText("First task"), ready: Boolean(draft.task.trim()) },
    ...(draft.outcomeEnabled ? [{ label: uiText("Outcome"), ready: outcomeReady }] : []),
  ];
  const allReady = readiness.every((entry) => entry.ready);
  return <Card className="ui-stack">
    <InlineNotice tone="info" icon={<Info />}>
      {uiText("Awaken will check your draft, publish this reviewed version, create a Session, and send the first task. Later edits will not change this Session.")}
    </InlineNotice>
    {!canRun && <InlineNotice tone="warning" actions={onConfigure && <Button variant="secondary" onClick={onConfigure}>{uiText("Configure Agent")}</Button>}>
      {uiText("Review the configuration before publishing or starting a Session.")}
    </InlineNotice>}
    <p className="hint">{uiText("This choice applies to the first run only. You can choose another Environment when creating later Sessions.")}</p>
    <VaultPicker selected={vaultIds} onChange={onVaultIdsChange} />
    <strong>{uiText("Start with the result you need")}</strong>
    <TextAreaField label={uiText("Task sent to the new Session")} rows={4} value={draft.task}
      hint={uiText("Describe the result you need and include a small sample or the information to check.")}
      placeholder={uiText("Describe the result you need and include a small sample or the information to check.")}
      onChange={(event) => draft.setTask(event.target.value)} />
    <label className="quickstart-outcome-toggle"><input type="checkbox" checked={draft.outcomeEnabled}
      onChange={(event) => draft.setOutcomeEnabled(event.target.checked)} />
      <span>{uiText("Have the Agent self-evaluate against a rubric until it passes (optional)")}
        {draft.outcomeProposed && !draft.outcomeEnabled && <> · {uiText("this template proposes one")}</>}
      </span>
    </label>
    {draft.outcomeEnabled && <OutcomeFields draft={draft.outcomeDraft} onChange={draft.setOutcomeDraft} />}
    <div className="readiness-list">{readiness.map((entry) => <div className="readiness-item" key={entry.label} data-ready={entry.ready}>
      <span>{entry.ready ? <Check /> : <Circle />}</span><span>{entry.label}</span>
    </div>)}</div>
    <Button variant="primary" disabled={!allReady || pending} onClick={() => onReviewRun({
      environmentId, vaultIds, task: draft.task.trim(), outcome: draft.outcomeEnabled && outcomeReady ? draft.outcomeDraft : undefined,
    })}>{pending ? uiText("Starting…") : uiText("Review, publish & run")} <ArrowRight /></Button>
  </Card>;
}
