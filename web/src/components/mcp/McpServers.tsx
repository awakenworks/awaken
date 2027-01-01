// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: The Workspace MCP server list and its create/remove entry points, projected from the
// @formal reason: config plane. Classification only, not formal evidence.
import { text as uiText, useTranslationUpdates } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useEffect, useRef, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button, InlineNotice } from "@awaken/ui/core";
import { Link, useParams, useSearchParams } from "react-router";
import { api, ws } from "../../lib/api/client";
import { useApp } from "../../lib/app-state";
import type { McpConfigurationView, McpDefinition } from "../../lib/api/mcp-types";
import { mcpAddress } from "../../lib/api/mcp-types";
import McpServerForm from "./McpServerForm";
import McpServerDetail from "./McpServerDetail";
import McpAgentInventory from "./McpAgentInventory";
import { TextField, useConfirm } from "../ui";
import { objectsAuthoringHandoff, objectAuthoringServer, objectAuthoringServers, type ObjectsAuthoringHandoff } from "../../lib/objects-authoring-handoff";

export default function McpServers({ credentialsOnly = false }: { credentialsOnly?: boolean }) {
  return <McpWorkspace key={ws("/v1/config/mcp-servers")} credentialsOnly={credentialsOnly} />;
}

function McpWorkspace({ credentialsOnly }: { credentialsOnly: boolean }) {
  useTranslationUpdates();
  const app = useApp(); const confirm = useConfirm(); const qc = useQueryClient();
  const { ws: workspaceId = "default" } = useParams();
  const queryKey = ["mcp-configuration", workspaceId];
  const data = useQuery({ queryKey, queryFn: () => api.get<McpConfigurationView>(ws("/v1/config/mcp-servers")), retry: false });
  const [search, setSearch] = useState("");
  const [searchParams, setSearchParams] = useSearchParams();
  const selected = searchParams.get("server") ?? "";
  const setSelected = (key: string) => setSearchParams(current => {
    const next = new URLSearchParams(current);
    if (key) next.set("server", key); else next.delete("server");
    return next;
  });
  const [editing, setEditing] = useState<McpDefinition | null | undefined>();
  const [sourceUrl, setSourceUrl] = useState("");
  const [handoff, setHandoff] = useState<ObjectsAuthoringHandoff>();
  const handoffEndpoint = useRef<string | undefined>(undefined);
  const embedded = new URLSearchParams(location.search).get("embed") === "object-authoring";
  useEffect(() => {
    if (!embedded || window.parent === window) return;
    setHandoff(undefined); handoffEndpoint.current = undefined;
    const receive = (event: MessageEvent) => {
      if (event.source !== window.parent || event.origin === "null") return;
      const request = objectsAuthoringHandoff(event.data);
      if (!request) return;
      const accepted = !handoffEndpoint.current || handoffEndpoint.current === request.endpoint;
      if (accepted) { handoffEndpoint.current = request.endpoint; setHandoff(request); }
      window.parent.postMessage({ type: "awaken.objects-authoring.received", version: 1, id: request.id, accepted }, event.origin);
    };
    window.addEventListener("message", receive);
    // No content, token or user identity is present in this readiness signal.
    window.parent.postMessage({ type: "awaken.objects-authoring.ready", version: 1 }, "*");
    return () => window.removeEventListener("message", receive);
  }, [embedded, app.workspaceId]);
  useEffect(() => setSourceUrl(data.data?.catalog.source_url ?? ""), [data.data?.catalog.source_url]);
  const refresh = () => { void qc.invalidateQueries({ queryKey }); };
  const reload = async () => { await data.refetch(); save.reset(); remove.reset(); source.reset(); sync.reset(); };
  const save = useMutation({ mutationFn: (definition: McpDefinition) => api.put(ws("/v1/config/mcp-servers"), { expected_revision: data.data!.revision, definition }), onSuccess: (_value, definition) => { setEditing(undefined); setSelected(`local:${definition.id}`); refresh(); } });
  const remove = useMutation({ mutationFn: (key: string) => api.post(ws(`/v1/config/mcp-servers/${encodeURIComponent(key)}/remove`), { expected_revision: data.data!.revision }), onSuccess: () => { setSelected(""); refresh(); } });
  const source = useMutation({ mutationFn: () => api.put(ws("/v1/config/mcp-catalog/source"), { expected_revision: data.data!.revision, url: sourceUrl.trim() || null }), onSuccess: refresh });
  const sync = useMutation({ mutationFn: () => api.post(ws("/v1/config/mcp-catalog/sync")), onSuccess: refresh });
  const offered = handoff ? objectAuthoringServers(data.data?.servers ?? [], handoff.endpoint) : data.data?.servers;
  const filtered = offered?.filter((row) => `${row.definition.name} ${row.definition.description} ${mcpAddress(row.definition)}`.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase()));
  const current = handoff ? objectAuthoringServer(data.data?.servers ?? [], handoff.endpoint, selected)
    : data.data?.servers.find((row) => row.key === selected);
  // The open form owns save rejection; do not announce it again behind it.
  const error = data.error || (editing === undefined ? save.error : null) || remove.error || source.error || sync.error;
  return <div className="ui-stack mcp-config">
    {handoff ? <details><summary>{uiText("Object type authoring")}</summary><p style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{handoff.text}</p></details> : null}
    <p className="hint">{uiText("Choose a server, select the account to use, and test it. Credentials stay in their existing Vault.")}</p>
    {!credentialsOnly && <div className="row"><Button variant="primary" disabled={!data.data || data.isError} onClick={() => { save.reset(); setEditing(null); }}>{uiText("Add MCP server")}</Button>
      <Link to={`/w/${app.workspaceId}/vaults`}>{uiText("Manage Vaults")}</Link></div>}
    {data.isPending && <p role="status">{uiText("Loading MCP servers…")}</p>}
    {error instanceof Error && <ApiProblemNotice error={error} actions={<Button disabled={data.isFetching} onClick={() => void reload()}>{uiText("Reload configuration")}</Button>}><p>{uiText("Reload the latest configuration, review your changes, then retry. Draft fields are kept.")}</p></ApiProblemNotice>}
    <TextField label={uiText("Search MCP servers")} value={search} onChange={(e) => setSearch(e.target.value)} />
    {data.isSuccess && !filtered?.length && <p role="status">{(search ? uiText("No servers match your search.") : uiText("No MCP servers configured yet."))}</p>}
    <div className="template-grid">
      {(!handoff || !current) && filtered?.map((row) => <button className="template-card" key={row.key} aria-pressed={selected === row.key} data-selected={selected === row.key} onClick={() => setSelected(row.key)}>
        <strong>{row.definition.name}</strong><span>{row.definition.description}</span><small>{(row.definition.transport.type === "url" ? "HTTP" : uiText("Sandbox stdio"))} · {row.origin}</small>
      </button>)}
    </div>
    {selected && data.isSuccess && !current && <InlineNotice tone="warning" actions={<Button onClick={() => setSelected("")}>{uiText("Back to server list")}</Button>}>
      {uiText("This MCP server is not available in the current Workspace.")}
    </InlineNotice>}
    {current && <>{(!handoff || (offered?.length ?? 0) > 1) && <Button onClick={() => setSelected("")}>{uiText("Back to server list")}</Button>}<McpServerDetail key={`${workspaceId}:${current.key}:${current.target_fingerprint}`} row={current} revision={data.data!.revision} onChanged={refresh} authoringRequest={handoff} />
      {!credentialsOnly && current.origin === "local" && <div className="row">
        <Button onClick={() => { save.reset(); setEditing(current.definition); }}>{uiText("Edit server")}</Button>
        <Button disabled={remove.isPending} onClick={async () => {
          if (await confirm({ title: uiText("Remove this local definition?"), body: uiText("Its default account selection is removed too. Published Agents and Sessions keep their existing bindings."), confirmLabel: uiText("Remove definition"), danger: true })) remove.mutate(current.key);
        }}>{uiText("Remove local definition")}</Button>
      </div>}</>}
    {editing !== undefined && <McpServerForm onReload={() => void reload()} key={editing?.id ?? "new"} initial={editing ?? undefined} suggestedUrl={editing === null ? handoff?.endpoint : undefined} pending={save.isPending} error={save.error instanceof Error ? save.error : null} onSave={(definition) => save.mutate(definition)} onClose={() => setEditing(undefined)} />}
    {sync.isSuccess && <p role="status">{uiText("Catalog synchronized.")}</p>}
    {source.isSuccess && <p role="status">{uiText("Catalog source saved.")}</p>}
    {!credentialsOnly && <details><summary>{uiText("Catalog synchronization")}</summary><div className="ui-stack">
      <p className="hint">{uiText("Optional HTTPS catalog source. Background refresh runs every 5 minutes. Failed downloads retain the last accepted catalog; local definitions and account defaults are not overwritten.")}</p>
      <TextField label={uiText("Catalog source URL")} value={sourceUrl} disabled={source.isPending || sync.isPending} onChange={(e) => { setSourceUrl(e.target.value); source.reset(); sync.reset(); }} placeholder="https://…/mcp-catalog.json" />
      <div className="row"><Button disabled={source.isPending || !data.data} onClick={() => source.mutate()}>{uiText("Save catalog source")}</Button>
        <Button disabled={sync.isPending || !data.data?.catalog.source_url} onClick={() => sync.mutate()}>{uiText("Sync now")}</Button></div>
      <span className="mut">{uiText("Catalog revision")} {data.data?.catalog.revision}</span>
    </div></details>}
    {!credentialsOnly && <details><summary>{uiText("Existing Agent bindings")}</summary><McpAgentInventory /></details>}
  </div>;
}
