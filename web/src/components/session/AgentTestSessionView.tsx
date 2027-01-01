// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Agent test Sessions reuse the Session log owner for history, admission, approval and Stop.
import { Button, Card } from "@awaken/ui/core";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useQuery } from "@tanstack/react-query";
import { useEffect } from "react";
import { Link } from "react-router";
import { text as uiText, useTranslationUpdates } from "../../i18n";
import { api, ws } from "../../lib/api/client";
import type { Session } from "../../lib/api/types";
import { useApp } from "../../lib/app-state";
import { useSessionLog } from "../../lib/useSessionLog";
import { Pill, useConfirm } from "../ui";
import { TranscriptView } from "./Transcript";

/** Same SessionLog owner as Session detail: committed history, admission,
 * approval and Stop share transport identity. No test lifecycle is stored. */
export default function AgentTestSessionView({ session, title, onActive }: {
  session: Session;
  title: string;
  onActive: (active: boolean) => void;
}) {
  useTranslationUpdates();
  const { workspaceId } = useApp();
  const confirm = useConfirm();
  const base = ws(`/v1/sessions/${session.id}`);
  const current = useQuery({ queryKey: ["session", workspaceId, session.id], queryFn: () => api.get<Session>(base), refetchInterval: 5000 });
  const log = useSessionLog(base, ["session-events", workspaceId, session.id], {
    sessionStatus: current.data?.status ?? session.status, live: true, followLive: true,
  });
  // Reuse the comparison parent's existing replacement/dismissal lock. An
  // unknown response is still local activity even if a later Run reads ended;
  // that observation is not its receipt and must not permit replacement.
  useEffect(() => { onActive(log.presentation.active || Boolean(log.unknownToolResponse)); }, [log.presentation.active, log.unknownToolResponse, onActive]);
  const stop = async () => {
    if (!await confirm({ title: uiText("Stop the current run?"), body: uiText("The current model turn is interrupted. The conversation and completed work remain available, and you can send a new message afterwards."), confirmLabel: uiText("Stop run"), danger: true })) return;
    try { await log.send([{ type: "user.interrupt" }]); void current.refetch(); }
    catch { /* SessionLog owns and displays the exact refusal. */ }
  };
  return <Card className="agent-comparison-session ui-stack" aria-label={title}>
    <div className="row"><h3>{title}</h3><Pill tone="neutral">{uiText(log.presentation.phase)}</Pill></div>
    <div className="row">
      <Link to={`/w/${workspaceId}/sessions/${session.id}`}>{uiText("Open full Session")}</Link>
      <Button disabled={!log.presentation.admission.canInterrupt} onClick={() => void stop()}>{uiText("Stop run")}</Button>
    </div>
    <p className="hint">{uiText("Executed version: v{value0}", { values: { value0: session.agent.version } })}</p>
    {current.error ? <ApiProblemNotice error={current.error} tone="warning" actions={<Button onClick={() => void current.refetch()}>{uiText("Retry Session status")}</Button>} /> : null}
    <TranscriptView sessionLog={log} inputBase={base} composer={false} />
  </Card>;
}
