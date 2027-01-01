// @formal surface requirement=control.admin_publication.audited_publication
// @formal reason: The publication dialogs over the existing Agent editor: they gather a publish or
// @formal reason: rollback intent and show what the config plane answered, without owning versioning or
// @formal reason: the audit the server writes. Classification only, not formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { ArrowRight, Check, Info } from "@awaken/ui/icons";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
import type { AgentConfig, AgentToolsetMemberCap, InputBinding, PluginCap, RuntimeCap } from "../../lib/api/types";
import { Modal } from "../ui";
import type { OutcomeDraft } from "../../lib/session-outcome";
import ConfigDiff from "./ConfigDiff";
import PublicationSnapshotSummary from "./PublicationSnapshotSummary";

export interface QuickRunIntent {
  environmentId: string;
  vaultIds?: string[];
  task: string;
  /** The optional Outcome the operator opted into. Creation sends it as a
   * second initial event, so it is reviewed here alongside the first task
   * rather than arriving unseen in the new Session. */
  outcome?: OutcomeDraft;
}

export default function AgentPublicationModals({
  config,
  baseline,
  resources,
  resourceRevision,
  quickRunIntent,
  quickRunPending,
  quickRunError,
  showPublish,
  publishPending,
  onCloseQuickRun,
  onConfirmQuickRun,
  onClosePublish,
  onConfirmPublish,
  runtimes,
  plugins,
  toolMembers,
}: {
  config: AgentConfig;
  baseline: Partial<AgentConfig>;
  resources: InputBinding[];
  resourceRevision: number;
  quickRunIntent?: QuickRunIntent;
  quickRunPending: boolean;
  quickRunError?: Error;
  showPublish: boolean;
  publishPending: boolean;
  onCloseQuickRun: () => void;
  onConfirmQuickRun: (intent: QuickRunIntent) => void;
  onClosePublish: () => void;
  onConfirmPublish: () => void;
  runtimes: RuntimeCap[];
  plugins: PluginCap[];
  toolMembers: AgentToolsetMemberCap[];
}) {
  useTranslationUpdates();
  const { generation: _generation, ...reviewedConfig } = config;
  const { generation: _baselineGeneration, ...reviewedBaseline } = baseline;
  return (
    <>
      {quickRunIntent && (
        <Modal
          title={uiText("Review the first real run")}
          width="min(780px, 92vw)"
          onClose={() => !quickRunPending && onCloseQuickRun()}
          footer={
            <>
              <Button disabled={quickRunPending} onClick={onCloseQuickRun}>{uiText("Cancel")}</Button>
              <Button variant="primary" disabled={quickRunPending} onClick={() => onConfirmQuickRun(quickRunIntent)}>
                {(quickRunPending ? uiText("Publishing & starting…") : uiText("Publish & run"))} <ArrowRight />
              </Button>
            </>
          }
        >
          <InlineNotice tone="info" icon={<Info />}>
            <span>{uiText("Awaken will check your draft, publish this reviewed version, create a Session, and send the first task. Later edits will not change this Session.")}</span>
          </InlineNotice>
          {(quickRunIntent.vaultIds?.length ? <p>{uiText("First-run Vaults")}: {quickRunIntent.vaultIds.join(", ")}</p> : null)}
          <PublicationSnapshotSummary
            sourceRevision={config.generation}
            resourceRevision={resourceRevision}
            resources={resources}
            config={config}
            runtimes={runtimes}
            plugins={plugins}
            toolMembers={toolMembers}
          />
          <Card style={{ marginTop: 12 }}>
            <div><strong>{uiText("Environment")}</strong> · <code>{quickRunIntent.environmentId}</code></div>
            <div style={{ marginTop: 8 }}><strong>{uiText("First task")}</strong></div>
            <p style={{ whiteSpace: "pre-wrap" }}>{quickRunIntent.task}</p>
            {quickRunIntent.outcome && (
              <>
                <div style={{ marginTop: 8 }}>
                  <strong>{uiText("Outcome")}</strong>{" "}
                  <span className="mut">
                    {uiText("at most {value0} revisions", { values: { value0: quickRunIntent.outcome.maxIterations } })}
                  </span>
                </div>
                <p style={{ whiteSpace: "pre-wrap" }}>{quickRunIntent.outcome.description}</p>
                <p className="hint" style={{ whiteSpace: "pre-wrap" }}>{quickRunIntent.outcome.rubric}</p>
              </>
            )}
          </Card>
          <div style={{ marginTop: 14 }}>
            <strong>{uiText("Agent configuration changes")}</strong>
            <div style={{ marginTop: 8 }}><ConfigDiff before={reviewedBaseline} after={reviewedConfig} /></div>
          </div>
          {quickRunError && <div className="err">{quickRunError.message}</div>}
        </Modal>
      )}

      {showPublish && (
        <Modal
          title={uiText("Publish changes?")}
          width="min(760px, 92vw)"
          onClose={onClosePublish}
          footer={
            <>
              <Button onClick={onClosePublish}>{uiText("Cancel")}</Button>
              <Button variant="primary" disabled={publishPending} onClick={onConfirmPublish}>
                {uiText("Publish")} <ArrowRight />
              </Button>
            </>
          }
        >
          <InlineNotice tone="success" icon={<Check />}>
            <span>{uiText("The draft passed all checks. Review the changes below before making this version available for new Sessions.")}</span>
          </InlineNotice>
          <PublicationSnapshotSummary
            sourceRevision={config.generation}
            resourceRevision={resourceRevision}
            resources={resources}
            config={config}
            runtimes={runtimes}
            plugins={plugins}
            toolMembers={toolMembers}
          />
          <div style={{ marginTop: 16 }}>
            <strong>{uiText("Agent configuration changes")}</strong>
            <div style={{ marginTop: 10 }}><ConfigDiff before={reviewedBaseline} after={reviewedConfig} /></div>
          </div>
        </Modal>
      )}
    </>
  );
}
