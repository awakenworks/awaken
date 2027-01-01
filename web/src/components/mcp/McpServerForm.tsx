// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: Authoring form for one MCP server definition. It submits a whole configuration for the
// @formal reason: server to validate and never writes partial state or credential material. Classification
// @formal reason: only, not formal evidence.
import { text as uiText, useTranslationUpdates, RichText as UiText } from "../../i18n";
import ApiProblemNotice from "../app/ApiProblemNotice";
import { useState } from "react";
import { Button } from "@awaken/ui/core";
import { Modal, TextField, TextAreaField, useConfirm } from "../ui";
import { useUnsavedGuard } from "../../lib/useUnsavedGuard";
import type { McpDefinition } from "../../lib/api/mcp-types";

export default function McpServerForm({ initial, suggestedUrl, pending, error, onSave, onClose, onReload }: {
  initial?: McpDefinition; suggestedUrl?: string; pending: boolean; error?: Error | null;
  onReload: () => void; onSave: (definition: McpDefinition) => void; onClose: () => void;
}) {
  useTranslationUpdates(); const confirm = useConfirm();
  const [draft, setDraft] = useState<McpDefinition>(initial ?? {
    id: "", name: "", description: "", icon: null, transport: { type: "url", url: suggestedUrl ?? "" }, prompts_as_skills: false,
  });
  const [httpUrl, setHttpUrl] = useState(initial ? (initial.transport.type === "url" ? initial.transport.url : "") : suggestedUrl ?? "");
  const [command, setCommand] = useState(initial?.transport.type === "sandbox_stdio" ? initial.transport.command : "");
  const [changed, setChanged] = useState(false);
  useUnsavedGuard(changed && !pending, uiText("Leave without saving MCP server changes?"));
  const [args, setArgs] = useState(initial?.transport.type === "sandbox_stdio" ? (initial.transport.args ?? []).join("\n") : "");
  const [shareCatalog, setShareCatalog] = useState(initial?.transport.type === "sandbox_stdio" && initial.transport.share_tool_catalog === true);
  const stdio = (command: string, args: string, share = shareCatalog): McpDefinition["transport"] => ({
    type: "sandbox_stdio", command, args: args.split("\n").filter(Boolean),
    ...(share && { share_tool_catalog: true }),
  });
  const patch = (value: Partial<McpDefinition>) => { setChanged(true); setDraft((d) => ({ ...d, ...value })); };
  const close = async () => {
    if (pending) return;
    if (!changed || await confirm({ title: uiText("Discard unsaved server changes?"), confirmLabel: uiText("Discard") })) onClose();
  };
  return <Modal title={(initial ? uiText("Edit MCP server") : uiText("Add MCP server"))} onClose={() => void close()}>
    <form className="ui-stack" onSubmit={(event) => { event.preventDefault(); if (!pending) onSave(draft); }}>
      <fieldset disabled={pending} className="mcp-fields ui-stack">
      <TextField label={uiText("Server ID")} required maxLength={80} pattern="(?:[A-Za-z0-9_]|-)+" title={uiText("Use letters, numbers, hyphens or underscores")} value={draft.id} disabled={Boolean(initial)} onChange={(e) => patch({ id: e.target.value })} />
      <TextField label={uiText("Display name")} required maxLength={256} value={draft.name} onChange={(e) => patch({ name: e.target.value })} />
      <TextAreaField label={uiText("Description")} maxLength={4096} value={draft.description} onChange={(e) => patch({ description: e.target.value })} />
      <TextField label={uiText("Icon URL · optional")} type="url" pattern="https://.*" value={draft.icon ?? ""} placeholder="https://…" onChange={(e) => patch({ icon: e.target.value || null })} />
      <label className="ui-field"><span>{uiText("Transport")}</span><select className="ui-input" aria-label={uiText("Transport")} value={draft.transport.type}
        onChange={(e) => patch({ transport: e.target.value === "url" ? { type: "url", url: httpUrl } : stdio(command, args) })}>
        <option value="url">HTTP</option><option value="sandbox_stdio"><UiText message="Sandbox stdio" /></option>
      </select></label>
      {(draft.transport.type === "url" ? <TextField label={uiText("MCP URL")} required type="url" pattern="https?://.*" value={draft.transport.url} onChange={(e) => { setHttpUrl(e.target.value); patch({ transport: { type: "url", url: e.target.value } }); }} /> : <><TextField label={uiText("Sandbox command")} required value={draft.transport.command} onChange={(e) => { setCommand(e.target.value); patch({ transport: stdio(e.target.value, args) }); }} />
          <TextAreaField label={uiText("Arguments · one per line")} value={args} onChange={(e) => { setArgs(e.target.value); patch({ transport: stdio(command, e.target.value) }); }} />
          <label><input type="checkbox" checked={shareCatalog} onChange={(e) => {
            const share = e.target.checked;
            setShareCatalog(share);
            if (draft.transport.type === "sandbox_stdio") patch({ transport: { ...draft.transport, share_tool_catalog: share || undefined } });
          }} /> {uiText("Share discovered tools in this workspace")}</label>
          {shareCatalog && <p className="hint">{uiText("Enable only when the tool list depends on the pinned image and command, and is suitable for everyone with access to this configuration.")}</p>}
          <p className="hint">{uiText("The command must exist inside the selected Session environment. Uploaded scripts use their /mnt/session/uploads path.")}</p></>)}
      <label><input type="checkbox" checked={draft.prompts_as_skills ?? false} onChange={(e) => patch({ prompts_as_skills: e.target.checked })} /> {uiText("Expose MCP prompts as Skills")}</label>
      {error && <ApiProblemNotice error={error} actions={<Button type="button" onClick={onReload}>{uiText("Reload configuration")}</Button>} />}
      <Button variant="primary" type="submit" disabled={pending || !draft.id.trim() || !draft.name.trim()}>{uiText("Save server")}</Button>
      </fieldset>
    </form>
  </Modal>;
}
