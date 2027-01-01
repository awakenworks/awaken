// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Detail view of one authored MCP server — definition, default choices and binding preview
// @formal reason: — all projected from the config plane it edits through. Classification only, not formal
// @formal reason: evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useId, useState } from "react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { Button, Card, InlineNotice } from "@awaken/ui/core";
import { useNavigate } from "react-router";
import { api, ws } from "../../lib/api/client";
import { useApp } from "../../lib/app-state";
import type { McpInspection, McpPreparedBinding, McpServerRow, McpStdioToolPreview } from "../../lib/api/mcp-types";
import type { Environment, Page } from "../../lib/api/types";
import { mcpAddress } from "../../lib/api/mcp-types";
import McpCredentialSelect from "./McpCredentialSelect";
import McpAgentSession from "./McpAgentSession";
import { objectTypeAuthoringAvailable, prepareMcpSessionBinding, type McpSessionPurpose } from "../../lib/mcp-agent-session";
import type { ObjectsAuthoringHandoff } from "../../lib/objects-authoring-handoff";

export default function McpServerDetail({ row, revision, onChanged, authoringRequest }: { row: McpServerRow; revision: number; onChanged: () => void; authoringRequest?: ObjectsAuthoringHandoff }) {
  useTranslationUpdates();
  const app = useApp(); const nav = useNavigate(); const defaultHintId = useId();
  const [credential, setCredential] = useState(row.default_matches_target ? row.default_credential?.vault_credential_id ?? "" : "");
  const [purpose, setPurpose] = useState<McpSessionPurpose>();
  const sessionPurpose = authoringRequest ? "object_authoring" : purpose;
  const debug = purpose !== undefined;
  const [inspection, setInspection] = useState<McpInspection>();
  const base = ws(`/v1/config/mcp-servers/${encodeURIComponent(row.key)}`);
  const selected = () => ({ expected_revision: revision, credential_id: credential || null });
  const check = useMutation({ mutationFn: () => api.post<McpInspection>(`${base}/inspect`, selected()), onSuccess: (result) => {
    setInspection(result);
    // The explicit connection check may reveal the authoring controls. It does
    // not start a Session/model turn or grant any additional tool permission.
    if (authoringRequest && objectTypeAuthoringAvailable(result)) setPurpose("object_authoring");
  } });
  const saveDefault = useMutation({ mutationFn: () => api.put(`${base}/default-credential`, selected()), onSuccess: onChanged });
  const prepareSession = (purpose: McpSessionPurpose) => {
    // Capture the original selection before either asynchronous read. The
    // child freezes this callback with its Session attempt, never fresh UI.
    const choice = selected();
    return prepareMcpSessionBinding(
      purpose,
      () => api.post<McpInspection>(`${base}/inspect`, choice).then((result) => { setInspection(result); return result; }),
      () => api.post<McpPreparedBinding>(`${base}/prepare`, choice),
    );
  };
  return <Card className="ui-stack mcp-detail">
    <div className="row">
      {(row.definition.icon ? <img src={row.definition.icon} alt="" width={28} height={28} /> : <span aria-hidden="true" className="badge">{row.definition.name.slice(0, 1)}</span>)}
      <strong>{row.definition.name}</strong><span className="mut">{(row.origin === "local" ? uiText("Local configuration") : uiText("Catalog preset"))}</span>
    </div>
    <p>{row.definition.description}</p>
    {authoringRequest ? <details><summary>{uiText("Connection details")}</summary><code style={{ overflowWrap: "anywhere" }}>{mcpAddress(row.definition)}</code></details>
      : <code style={{ overflowWrap: "anywhere" }}>{mcpAddress(row.definition)}</code>}
    {!row.default_matches_target && <InlineNotice tone="warning">{uiText("The endpoint changed. Choose a matching credential again.")}</InlineNotice>}
    <McpCredentialSelect disabled={check.isPending || saveDefault.isPending || debug} url={row.definition.transport.type === "url" ? row.definition.transport.url : undefined} value={credential} onChange={(choice) => { setCredential(choice?.id ?? ""); setInspection(undefined); check.reset(); saveDefault.reset(); setPurpose(undefined); }} />
    {row.definition.transport.type === "sandbox_stdio" && <p className="hint">{uiText("Sandbox stdio runs in the selected Session environment. This configuration does not inject Vault secrets into process arguments or environment variables.")}</p>}
    {row.definition.transport.type === "sandbox_stdio" && <StdioToolPreview key={revision} base={base} revision={revision} />}
    {!authoringRequest && <p id={defaultHintId} className="hint">{uiText("The default preselects an account when adding this server to an Agent. It does not change existing bindings.")}</p>}
    <div className="row" style={{ flexWrap: "wrap" }}>
      {!authoringRequest && <Button disabled={check.isPending || debug || row.definition.transport.type !== "url"} onClick={() => { setInspection(undefined); check.mutate(); }}>{(check.isPending ? uiText("Checking…") : uiText("Check connection"))}</Button>}
      {!authoringRequest && <Button aria-describedby={defaultHintId} disabled={saveDefault.isPending || check.isPending || debug} onClick={() => saveDefault.mutate()}>{uiText("Save default credential")}</Button>}
      {!authoringRequest && <Button disabled={check.isPending || saveDefault.isPending || debug} onClick={() => setPurpose("debug")}>{uiText("Test with an Agent")}</Button>}
      {!authoringRequest && objectTypeAuthoringAvailable(inspection) && <Button disabled={check.isPending || saveDefault.isPending || debug} onClick={() => setPurpose("object_authoring")}>{uiText("Design Object types")}</Button>}
      {!authoringRequest && <Button disabled={check.isPending || saveDefault.isPending} onClick={() => nav(`/w/${app.workspaceId}/agents/new?mcp=${encodeURIComponent(row.key)}`)}>{uiText("Use in a new Agent")}</Button>}
    </div>
    {saveDefault.isSuccess && <span role="status" className="mut">{uiText("Default saved. Existing Agents and Sessions are unchanged.")}</span>}
    {(check.error || saveDefault.error) instanceof Error && <ApiProblemNotice error={check.error || saveDefault.error} actions={<Button onClick={() => { onChanged(); check.reset(); saveDefault.reset(); }}>{uiText("Reload configuration")}</Button>} />}
    {inspection && <details open={!authoringRequest || undefined}>
      <summary>{uiText("Connection test result")} · <span role="status">{inspection.status}</span></summary>
      <div className="ui-stack" aria-label={uiText("Connection test result")}>
      <strong role="status">{inspection.status} {inspection.http_status ?? ""}</strong>
      <span className="mut">{uiText("Tested from Control")} · {inspection.checked_at} · {inspection.credential?.display_name ?? uiText("Anonymous")}</span>
      <p className="hint">{uiText("This checks authentication, initialization and tool discovery. Session execution still verifies its own environment.")}</p>
      {inspection.tools.map((tool) => <details key={tool.name}><summary>{tool.name}</summary><p>{tool.description}</p><pre style={{ overflow: "auto" }}>{JSON.stringify(tool.input_schema, null, 2)}</pre></details>)}
    </div></details>}
    {purpose === "debug" && <p className="hint">{uiText("The account is fixed for this debug session. Return to the server list to test a different account.")}</p>}
    {sessionPurpose && <McpAgentSession key={`${row.key}:${credential}:${sessionPurpose}`} prepare={() => prepareSession(sessionPurpose)} purpose={sessionPurpose} sourceName={row.definition.name}
      onIntentLockChange={authoringRequest ? (locked) => setPurpose(locked ? "object_authoring" : undefined) : undefined}
      initialMessage={sessionPurpose === "object_authoring" ? authoringRequest?.text : undefined} />}
  </Card>;
}

function StdioToolPreview({ base, revision }: { base: string; revision: number }) {
  useTranslationUpdates();
  const app = useApp();
  const [environment, setEnvironment] = useState("");
  const environments = useQuery({
    queryKey: ["environments", app.workspaceId],
    queryFn: () => api.get<Page<Environment>>(ws("/v1/environments")),
  });
  const preview = useQuery({
    queryKey: ["mcp-stdio-tools", app.workspaceId, base, revision, environment],
    queryFn: () => api.get<McpStdioToolPreview>(`${base}/tools?${new URLSearchParams({ expected_revision: String(revision), environment_id: environment })}`),
    retry: false,
  });
  const current = preview.data;
  const labels = {
    configured: uiText("From configuration"),
    discovered: uiText("Recently discovered"),
    stale: uiText("Discovery is stale"),
    pending: uiText("Tools have not been discovered"),
  };
  return <section className="ui-stack" aria-label={uiText("Tool preview")}>
    <label className="ui-field"><span>{uiText("Preview environment")}</span>
      <select className="ui-input" value={environment} onChange={(event) => setEnvironment(event.target.value)}>
        <option value="">{uiText("Choose an environment")}</option>
        {environments.data?.data.filter((item) => !item.archived_at).map((item) => <option key={item.id} value={item.id}>{item.name || item.id}</option>)}
      </select>
    </label>
    {(environments.isError || preview.isError) && <p role="alert">{uiText("Tool preview is unavailable")}</p>}
    {current && <>
      <p role="status">{labels[current.source]}{current.observed_at_unix_ms != null && <> · <time dateTime={new Date(current.observed_at_unix_ms).toISOString()}>{new Date(current.observed_at_unix_ms).toLocaleString()}</time></>}</p>
      {!current.tools.length && current.source === "discovered" && <p>{uiText("No tools found")}</p>}
      {current.tools.map((tool) => <details key={tool.name}><summary>{tool.name}</summary><p>{tool.description}</p><pre style={{ overflow: "auto" }}>{JSON.stringify(tool.input_schema, null, 2)}</pre></details>)}
    </>}
  </section>;
}
