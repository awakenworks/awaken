// @formal surface requirement=resource.shared_state.logical_addressing
// @formal reason: Sandbox application scope and mutations are UI projections of externally enforced
// @formal reason: resources.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { Button } from "@awaken/ui/core";
import { useEffect, useMemo, useRef, useState } from "react";
import { DEFAULT_ENVIRONMENT_ID, createManagedSession, IdempotencyScope, issueApplicationAccessToken } from "../../lib/api/client";
import { draftPreviewSignature, registerDraftPreview, releaseDraftPreview, selectDraftPreviewAttempt, type DraftPreviewAttempt } from "../../lib/draft-preview";
import type { AgentConfig, InputBinding } from "../../lib/api/types";
import { EmptyState } from "../ui";
import { applicationProtocolAccessRequest, createApplicationProtocolAccess } from "../../lib/api/application-protocol";
import { type PreviewAccess } from "./ProtocolDebugger";
import { detectAgentIntegrationCapabilities } from "../../lib/agent-integration-code";
import AgentTestConversation, { AgentTestEffectsNotice } from "./AgentTestConversation";

export default function SandboxPane({
  draft,
  resources,
  canPreview,
  environmentId = DEFAULT_ENVIRONMENT_ID,
  onConfigure,
  environmentAvailable = true,
  initialMessage,
}: {
  draft: AgentConfig;
  resources: InputBinding[];
  canPreview: boolean;
  environmentId?: string;
  onConfigure?: (path?: string) => void;
  environmentAvailable?: boolean;
  initialMessage?: string;
}) {
  useTranslationUpdates();
  const previewId = useRef<string | undefined>(undefined);
  const previewAttempt = useRef<DraftPreviewAttempt | undefined>(undefined);
  const createIdentity = useRef(new IdempotencyScope("preview-session-create"));
  const signature = useMemo(() => draftPreviewSignature(draft, resources, environmentId), [draft, resources, environmentId]);
  const [access, setAccess] = useState<PreviewAccess>();
  const [previewedSignature, setPreviewedSignature] = useState<string>();
  const [starting, setStarting] = useState(false);
  const [startError, setStartError] = useState<Error | string>();
  const previewedName = useMemo(() => previewedSignature
    ? (JSON.parse(previewedSignature) as [AgentConfig, InputBinding[]])[0].name
    : draft.name, [previewedSignature, draft.name]);

  const start = async () => {
    setStarting(true);
    setStartError(undefined);
    const attempt = selectDraftPreviewAttempt(previewAttempt.current, signature);
    previewAttempt.current = attempt;
    const { externalThreadId, nextPreviewId } = attempt;
    let registered = false;
    try {
      await registerDraftPreview(nextPreviewId, draft, resources);
      registered = true;
      const request = {
        agent: nextPreviewId,
        environment_id: environmentId,
      };
      const session = await createManagedSession(request, createIdentity.current);
      const token = await issueApplicationAccessToken(applicationProtocolAccessRequest(externalThreadId, session.id));
      const previousPreviewId = previewId.current;
      previewId.current = nextPreviewId;
      previewAttempt.current = undefined;
      createIdentity.current.complete();
      setAccess(createApplicationProtocolAccess({ sessionId: session.id, threadId: externalThreadId, agentId: nextPreviewId }, token));
      setPreviewedSignature(signature);
      if (previousPreviewId) {
        void releaseDraftPreview(previousPreviewId).catch(() => undefined);
      }
    } catch (error) {
      if (registered) {
        void releaseDraftPreview(nextPreviewId).catch(() => undefined);
      }
      setStartError(error instanceof Error ? error : String(error));
    } finally {
      setStarting(false);
    }
  };

  useEffect(() => () => {
    if (previewId.current) {
      void releaseDraftPreview(previewId.current).catch(() => undefined);
    }
  }, []);

  // Admission of a NEW preview must not hide the last admitted Session or its
  // stop/protocol controls when the operator makes the current Draft invalid.
  if ((!canPreview || !environmentAvailable) && !access) {
    return (
      <EmptyState
        title={uiText(environmentAvailable ? "Complete the runnable fields to Try" : "Choose an available test environment")}
        hint={uiText(environmentAvailable ? "A system prompt and a resolvable model are required. Saving and publishing are not required." : "Choose or reconnect an environment above. Your draft stays unchanged.")}
        action={environmentAvailable && onConfigure ? <Button onClick={() => onConfigure()}>{uiText("Complete test setup")}</Button> : undefined}
      />
    );
  }

  if (!access) {
    return (
      <EmptyState
        title={uiText("Try the current draft")}
        hint={uiText("Awaken compiles an isolated, temporary snapshot of the current fields and resources. It is never saved or published as an Agent.")}
        action={
          <div className="col" style={{ gap: 8, alignItems: "center" }}>
            <AgentTestEffectsNotice />
            <Button variant="primary" disabled={starting} onClick={() => void start()}>
              {(starting ? uiText("Authorizing…") : uiText("Start preview"))}
            </Button>
            {startError && <ApiProblemNotice error={startError} actions={onConfigure ? <Button variant="secondary" onClick={() => onConfigure()}>{uiText("Review configuration")}</Button> : undefined} />}
          </div>
        }
      />
    );
  }

  return (
    <AgentTestConversation
      key={access.threadId}
      agentName={previewedName}
      access={access}
      stale={previewedSignature !== signature}
      restarting={starting}
      canRestart={canPreview && environmentAvailable}
      startError={startError}
      onNew={() => void start()}
      onConfigure={onConfigure}
      initialMessage={initialMessage}
      integrationContext={{ agentId: draft.id, environmentId }}
      capabilities={detectAgentIntegrationCapabilities(draft, resources)}
    />
  );
}
