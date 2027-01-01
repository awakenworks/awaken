// @formal surface requirement=runtime.executable_snapshots.immutable_snapshot
// @formal reason: Published tests execute an exact publication, never a latest Draft projection.
import { Button } from "@awaken/ui/core";
import { useRef, useState } from "react";
import { Link } from "react-router";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { createManagedSession, IdempotencyScope, issueApplicationAccessToken } from "../../lib/api/client";
import type { Agent, CreateSessionRequest, Session } from "../../lib/api/types";
import { applicationProtocolAccessRequest, createApplicationProtocolAccess, type ApplicationProtocol } from "../../lib/api/application-protocol";
import { safeAgentVersion } from "../../lib/agent-versions";
import { useApp } from "../../lib/app-state";
import type { PreviewAccess } from "./ProtocolDebugger";
import { detectAgentIntegrationCapabilities } from "../../lib/agent-integration-code";
import AgentTestConversation, { AgentTestEffectsNotice } from "./AgentTestConversation";

/** Executes an exact publication, never a saved/latest Draft projection. The
 * existing Session create and narrow application-token authorities are reused. */
export default function PublishedAgentTest({ selected, environmentId, enabled, initialProtocol }: {
  selected?: Pick<Agent, "id" | "version"> & Partial<Pick<Agent, "tools" | "mcp_servers">>;
  environmentId: string;
  enabled: boolean;
  initialProtocol?: ApplicationProtocol;
}) {
  useTranslationUpdates();
  const { workspaceId } = useApp();
  const attempt = useRef<{ signature: string; agentId: string; request: CreateSessionRequest; threadId: string; identity: IdempotencyScope; session?: Session } | undefined>(undefined);
  const [access, setAccess] = useState<PreviewAccess>();
  const [session, setSession] = useState<Session>();
  const [testedSignature, setTestedSignature] = useState<string>();
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState<Error | string>();
  const signature = JSON.stringify([selected?.id, selected?.version, environmentId]);
  const canStart = enabled && selected !== undefined && safeAgentVersion(selected.version);

  const start = async () => {
    if (!canStart || !selected || starting) return;
    setStarting(true); setError(undefined);
    let current = attempt.current;
    if (!current || current.signature !== signature) {
      current = { signature, agentId: selected.id, threadId: crypto.randomUUID(), identity: new IdempotencyScope("published-agent-test"),
        // Freeze even presentation fields: changing locale after an unknown
        // create must not rotate the canonical payload's idempotency key.
        request: { agent: { id: selected.id, type: "agent", version: selected.version }, environment_id: environmentId,
          title: uiText("Published Agent test · v{value0}", { values: { value0: selected.version } }) } };
      attempt.current = current;
    }
    try {
      // Token failure retries authorization of the ACKNOWLEDGED Session, not
      // another create. Unknown creates retain their original idempotency key.
      if (!current.session) {
        current.session = await createManagedSession(current.request, current.identity);
        current.identity.complete();
      }
      const token = await issueApplicationAccessToken(applicationProtocolAccessRequest(current.threadId, current.session.id));
      setSession(current.session);
      setAccess(createApplicationProtocolAccess({ sessionId: current.session.id, threadId: current.threadId, agentId: current.agentId }, token));
      setTestedSignature(current.signature);
      attempt.current = undefined;
    } catch (cause) { setError(cause instanceof Error ? cause : String(cause)); }
    finally { setStarting(false); }
  };

  return <div className="ui-stack">
    {attempt.current?.session && attempt.current.session.id !== session?.id
      ? <Link to={`/w/${workspaceId}/sessions/${attempt.current.session.id}`}>{uiText("Open prepared Session")}</Link> : null}
    {!access ? <>
      <p>{uiText("This test uses the selected publication and its frozen resource bindings. Unsaved Draft edits are not included.")}</p>
      <AgentTestEffectsNotice />
      <Button disabled={!canStart || starting} loading={starting} loadingLabel={uiText("Authorizing…")} onClick={() => void start()}>{uiText("Start published test")}</Button>
      {error ? <ApiProblemNotice error={error} /> : null}
    </> : <AgentTestConversation key={access.threadId} access={access} agentName={session?.agent.name}
      initialProtocol={initialProtocol} integrationContext={{ agentId: session?.agent.id, agentVersion: session?.agent.version, environmentId: session?.environment_id }}
      capabilities={detectAgentIntegrationCapabilities(selected)}
      stale={testedSignature !== signature} restarting={starting} canRestart={canStart} startError={error} onNew={() => void start()}
      labels={{ scope: uiText("Published v{value0}", { values: { value0: session?.agent.version } }),
        restart: uiText("New published test"), conversation: uiText("Published test conversation"),
        stale: uiText("A different publication or Environment is selected. This Session still uses its original version."),
        emptyHint: uiText("This test uses the selected publication and its frozen resource bindings. Unsaved Draft edits are not included.") }} />}
  </div>;
}
