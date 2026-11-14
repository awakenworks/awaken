// @formal surface requirement=protocol.mcp.mcp_protocol
// @formal reason: The console's MCP debugging view: it drives the server-side inspection route and renders
// @formal reason: what that route returned, without opening an MCP client of its own or persisting a probe
// @formal reason: result. Classification only, not formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useRef, useState } from "react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { Button, Card } from "@awaken/ui";
import { Link } from "react-router";
import { api, ws, BUILTIN_LOCAL_ENVIRONMENT_ID } from "../../lib/api/client";
import type { Session } from "../../lib/api/types";
import { useSessionEnvironments, sessionEnvironmentAvailable } from "../../lib/session-environments";
import SessionEnvironmentPicker from "../session/SessionEnvironmentPicker";
import type { McpPreparedBinding } from "../../lib/api/mcp-types";
import { useApp } from "../../lib/app-state";
import { useModels } from "../../lib/useModels";
import { mcpSessionModel, newMcpAgentSessionAttempt, startMcpAgentSession, type McpAgentSessionAttempt, type McpSessionPurpose } from "../../lib/mcp-agent-session";
import Transcript from "../session/Transcript";
import Drawer from "../ui/Drawer";
import ModelsSurface from "../../surfaces/models";

export default function McpAgentSession({ prepare, purpose, sourceName, initialMessage, onIntentLockChange }: { prepare: () => Promise<McpPreparedBinding>; purpose: McpSessionPurpose; sourceName: string; initialMessage?: string; onIntentLockChange?: (locked: boolean) => void }) {
  useTranslationUpdates();
  const app = useApp(); const models = useModels();
  const [model, setModel] = useState("");
  const [environment, setEnvironment] = useState(BUILTIN_LOCAL_ENVIRONMENT_ID);
  const [session, setSession] = useState<Session>();
  const [manageModels, setManageModels] = useState(false);
  const operation = useRef<{ request: McpAgentSessionAttempt; prepare: () => Promise<McpPreparedBinding> } | undefined>(undefined);
  const authoring = purpose === "object_authoring";
  const [retryLocked, setRetryLocked] = useState(false);
  const environments = useSessionEnvironments();
  const selectedModel = operation.current?.request.model ?? mcpSessionModel(models.ready, model);
  const start = useMutation({ mutationFn: async () => {
    if (!selectedModel || (!operation.current && !models.ready.includes(selectedModel))) throw new Error(uiText("Choose a runnable model first."));
    operation.current ??= { request: newMcpAgentSessionAttempt(purpose, selectedModel, environment, sourceName), prepare };
    onIntentLockChange?.(true);
    setModel(operation.current.request.model);
    setRetryLocked(true);
    return startMcpAgentSession(operation.current.request, operation.current.prepare);
  }, onSuccess: (created) => { operation.current?.request.identity.complete(); setSession(created); } });
  const activeSession = useQuery({
    queryKey: ["session", app.workspaceId, session?.id],
    queryFn: () => api.get<Session>(ws(`/v1/sessions/${session!.id}`)),
    enabled: Boolean(session), refetchInterval: session ? 2000 : false,
  });
  const stop = useMutation({ mutationFn: () => api.post(ws(`/v1/sessions/${session!.id}/events`), { events: [{ type: "user.interrupt" }] }) });
  return <Card className="ui-stack">
    <strong>{authoring ? uiText("Object type authoring") : uiText("Live MCP test")}</strong>
    {authoring && <p className="hint">{uiText("Only type history, checks and candidate saves are enabled. Review saved versions in Objects; enabling a type and migrating records remain separate human actions.")}</p>}
    {(!session ? <>
      {models.error && <ApiProblemNotice error={models.error} actions={<Button onClick={models.retry}>{uiText("Retry models")}</Button>} />}
      {!models.loading && !models.ready.length && <Button variant="secondary" disabled={retryLocked || start.isPending} onClick={() => setManageModels(true)}>{uiText("Configure a model")}</Button>}
      <label className="ui-field"><span>{uiText("Model")}</span><select className="ui-input" aria-label={uiText("Model")} disabled={start.isPending || retryLocked} value={selectedModel} onChange={(e) => setModel(e.target.value)}>
        {models.ready.length > 1 && <option value="">{uiText("Choose a runnable model first.")}</option>}
        {model && !models.ready.includes(model) && <option value={model}>{model}</option>}
        {!models.ready.length && <option value="">{uiText("No runnable model")}</option>}
        {models.ready.map((id) => <option key={id} value={id}>{id}</option>)}
      </select></label>
      {authoring ? <details><summary>{uiText("Execution settings")}</summary>
        <SessionEnvironmentPicker value={environment} onChange={setEnvironment} label={uiText("Authoring environment")} disabled={start.isPending || retryLocked}
          environments={environments.data?.data} error={environments.error} onRetry={() => void environments.refetch()} />
      </details> : <SessionEnvironmentPicker value={environment} onChange={setEnvironment} label={uiText("Debug environment")} disabled={start.isPending || retryLocked}
        environments={environments.data?.data} error={environments.error} onRetry={() => void environments.refetch()} />}
      <p className="hint">{authoring ? uiText("Creates an isolated authoring Agent and a real Session using the selected account. Model usage is real and every tool call follows the existing approval flow.") : uiText("Creates an isolated debug Agent and a real Session using the selected account. Tool calls use the existing approval flow; model usage is real.")}</p>
      {retryLocked && start.isError && <p role="status">{uiText("Retry keeps the original account, model, environment and request identity. It does not create a different operation.")}</p>}
      {retryLocked && start.isError && operation.current && !operation.current.request.config && onIntentLockChange ? <Button variant="secondary" onClick={() => {
        // No Agent configuration/publication/Session write was reached. A
        // deliberate new selection may release this failed preparation only;
        // unknown save/publish/create outcomes stay locked to exact recovery.
        operation.current = undefined; setRetryLocked(false); start.reset(); onIntentLockChange(false);
      }}>{uiText("Change connection settings")}</Button> : null}
      {authoring && initialMessage ? <p className="hint">{uiText("Your request is kept. Review it in the conversation and send it when you are ready.")}</p> : null}
      <Button disabled={start.isPending || (!retryLocked && (!models.ready.includes(selectedModel) || !sessionEnvironmentAvailable(environment, environments.data?.data)))} onClick={() => start.mutate()}>{(start.isPending ? uiText("Starting…") : retryLocked ? uiText("Retry the same session") : authoring ? uiText("Start designing") : uiText("Start debug session"))}</Button>
    </> : <>
      <div className="row"><Link to={`/w/${app.workspaceId}/sessions/${session.id}`}>{uiText("Open full Session")}</Link>
        <Button disabled={stop.isPending} onClick={() => stop.mutate()}>{authoring ? uiText("Interrupt authoring run") : uiText("Interrupt debug run")}</Button></div>
      {stop.isSuccess && <p className="hint">{uiText("Interrupt submitted. Follow the Session events for settlement.")}</p>}
      <Transcript sessionStatus={activeSession.data?.status ?? session.status} initialMessage={initialMessage}
        base={ws(`/v1/sessions/${session.id}`)} queryKey={["session-events", app.workspaceId, session.id]} placeholder={authoring ? uiText("Describe the Object type to create or revise…") : uiText("Describe the MCP operation to test…")} />
    </>)}
    {activeSession.error instanceof Error && <ApiProblemNotice error={activeSession.error} actions={<Button onClick={() => void activeSession.refetch()}>{uiText("Retry Session status")}</Button>} />}
    {(start.error || stop.error) instanceof Error && <ApiProblemNotice error={start.error || stop.error} />}
    {manageModels && <Drawer title={uiText("Models")} onClose={() => { setManageModels(false); models.retry(); }}><ModelsSurface /></Drawer>}
  </Card>;
}
